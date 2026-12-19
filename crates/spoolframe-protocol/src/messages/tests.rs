//! The wire format: every message round-trips, and what an older peer
//! does not know is skipped or named, never a decode failure.

use std::fmt::Debug;
use std::time::Duration;

use crate::TrackPreferencesInfo;
use crate::codec::{self, CodecError, MAX_FRAME, round_trip};
use crate::{
    AudioAction, BitmapSubtitles, ChosenTracks, ConvertedAudio, ConvertedSubtitle, ConvertedVideo,
    Quality, SubtitleAction, TrackReason,
};
use crate::{
    AuthMethod, ConfirmPassword, Error, Event, Hello, LoginPassword, PROTOCOL_VERSION, PinProof,
    Reply, Request, RequestEnvelope, Response, ServerInfo, SessionId, SessionInfo, UserSummary,
    WhoAmIReply,
};
use crate::{
    Copies, SearchCounts, SearchGroup, SearchHit, SearchRequest, SearchResults, TitleCopy,
    TopResult,
};
use crate::{
    FinishPasskeyRegistration, FinishPasskeySignIn, PasskeyInfo, PasskeyRegistrationBegun,
    PasskeySignInBegun,
};
use crate::{PlannedAudio, PlannedSubtitle, PlaybackPlan, Selection, SubtitleDelivery};
use serde::Serialize;
use serde::de::DeserializeOwned;
use spoolframe_types::Delivery;
use spoolframe_types::{
    AudioCodec, ClientCapabilities, Container, SubtitleFormat, TrackPreferences, VideoCodec,
};
use spoolframe_types::{
    Item, Library, LibraryId, LibraryKind, Marker, MarkerKind, MediaId, MediaKind, MediaTracks,
    Movie, Namespace, Person, PersonId, PersonRole, PlaybackState, SearchKind, SearchScope,
};

fn movie() -> Item {
    Item::Movie(Movie {
        merge: Default::default(),
        id: MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap(),
        title: "Alien".into(),
        year: Some(1979),
        release_date: None,
        summary: None,
        content_rating: None,
        duration: Some(Duration::from_secs(7020)),
        cast: Vec::new(),
        artwork: Vec::new(),
        playback: PlaybackState::default(),
    })
}

fn markers() -> Vec<Marker> {
    vec![
        Marker {
            kind: MarkerKind::Intro,
            start: std::time::Duration::from_millis(258_865),
            end: std::time::Duration::from_millis(319_865),
            to_end: false,
        },
        Marker {
            kind: MarkerKind::Credits,
            start: std::time::Duration::from_millis(2_662_962),
            end: std::time::Duration::from_millis(2_709_958),
            to_end: true,
        },
    ]
}

fn search_results() -> SearchResults {
    SearchResults {
        top: Some(TopResult::Item(movie())),
        groups: vec![
            SearchGroup {
                kind: SearchKind::People,
                items: Vec::new(),
                people: vec![Person {
                    id: PersonId::new(Namespace::Plex, "actor-134469").unwrap(),
                    name: "Keanu Reeves".into(),
                    role: PersonRole::Actor,
                    count: Some(9),
                }],
                more: true,
                total: None,
                hidden: 0,
            },
            SearchGroup {
                kind: SearchKind::Episodes,
                items: Vec::new(),
                people: Vec::new(),
                more: false,
                total: Some(3),
                hidden: 3,
            },
        ],
        counts: SearchCounts {
            all: Some(12),
            movies: Some(1),
            shows: None,
            episodes: Some(3),
            music: Some(0),
        },
        year: Some(1979),
        without_year: vec![movie()],
    }
}

/// `item` as a paired server's hit, its title also on this server.
fn hit(item: Item) -> SearchHit {
    let fed = MediaId::federated(&"aaaaaaaaaaaaaaaa".parse().unwrap(), item.id());
    SearchHit {
        origin: Some(spoolframe_types::LibraryServer {
            server_id: "aaaaaaaaaaaaaaaa".parse().unwrap(),
            name: "Alice's server".into(),
            online: true,
        }),
        also_on: vec![TitleCopy {
            id: item.id().clone(),
            server: None,
        }],
        play_from: fed.clone(),
        item,
    }
}

/// P8-05: an Item reply's copies go only when there are some, and a reply
/// without them, an older server's, reads as none.
#[test]
fn an_item_s_copies_are_left_out_when_there_are_none() {
    let item = |copies| Reply::Item {
        item: movie(),
        children: Vec::new(),
        markers: spoolframe_types::Markers::default(),
        playlists: Vec::new(),
        liked: None,
        liked_children: Vec::new(),
        copies,
        show_type: None,
    };
    let json = serde_json::to_value(item(None)).unwrap();
    assert!(json.get("copies").is_none(), "{json}");
    let copies = Copies {
        origin: None,
        also_on: hit(movie()).also_on,
        play_from: movie().id().clone(),
    };
    let with = item(Some(copies.clone()));
    round_trip(with.clone());
    let Reply::Item { copies: read, .. } = codec::decode(&codec::encode(&with).unwrap()).unwrap()
    else {
        panic!("not an item");
    };
    assert_eq!(read, Some(copies));
}

/// P8-05: a hit's copies are optional on the wire, so a hit with none,
/// from this server, is its item and the id that plays.
#[test]
fn a_hit_needs_only_its_item_and_what_plays() {
    let json = serde_json::json!({
        "item": serde_json::to_value(movie()).unwrap(),
        "play_from": "plex:movie:1",
    });
    let hit: SearchHit = serde_json::from_value(json).unwrap();
    assert_eq!(hit.origin, None);
    assert!(hit.also_on.is_empty());
    assert_eq!(&hit.play_from, movie().id());
}

fn hello() -> Hello {
    Hello {
        protocol_version: PROTOCOL_VERSION,
        client_name: "spoolframe-linux".into(),
        client_version: "0.1.0".into(),
        platform: spoolframe_types::Platform::Linux,
        device_name: Some("Living room".into()),
        capabilities: Some(ClientCapabilities {
            video: [VideoCodec::H264].into(),
            audio: [AudioCodec::Aac].into(),
            containers: [Container::Matroska].into(),
            subtitles: [SubtitleFormat::Srt].into(),
            ..ClientCapabilities::default()
        }),
        experimental: Vec::new(),
        features: crate::Features::empty(),
        language: None,
    }
}

/// Requests of every kind, some of a kind several times.
fn requests() -> Vec<Request> {
    let id = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
    vec![
        Request::GetPreviews { id: id.clone() },
        Request::Hello(hello()),
        Request::AuthMethods,
        Request::LoginPassword(LoginPassword {
            username: "alice".into(),
            password: "hunter2".into(),
            remember: true,
        }),
        Request::Ping,
        Request::BeginDeviceSignIn { remember: true },
        Request::BeginDeviceSignIn { remember: false },
        Request::TrustedProfiles,
        Request::ResumeProfile {
            user_id: "local:0192f1c4-5b6e-7a3d-9c41-2e8f7b6a5d4c".into(),
        },
        Request::SetDeviceTrust {
            device: None,
            trusted: true,
            auto_login: true,
        },
        Request::SetDeviceTrust {
            device: Some("ab".repeat(32)),
            trusted: false,
            auto_login: false,
        },
        Request::ForgetDevice {
            device: "ab".repeat(32),
        },
        Request::AwaitDeviceSignIn {
            request: "r".into(),
        },
        Request::LookupDeviceSignIn {
            code: "BCDFGHJK".into(),
        },
        Request::BeginPasskeySignIn { username: None },
        Request::BeginPasskeySignIn {
            username: Some("alice".into()),
        },
        Request::FinishPasskeySignIn {
            signed: signed(),
            remember: false,
        },
        Request::FinishPasskeySignIn {
            signed: unhandled(),
            remember: false,
        },
        Request::BeginPasskeyRegistration,
        Request::FinishPasskeyRegistration(made()),
        Request::ListPasskeys,
        Request::RenamePasskey {
            id: "AQID".into(),
            name: "Alice's iPad".into(),
        },
        Request::RemovePasskey { id: "AQID".into() },
        Request::ConfirmPassword(ConfirmPassword {
            password: "hunter2".into(),
        }),
        Request::BeginConfirmPasskey,
        Request::FinishConfirmPasskey(signed()),
        Request::FinishConfirmPasskey(unhandled()),
        Request::ApproveDeviceSignIn {
            code: "BCDFGHJK".into(),
            remember: true,
        },
        Request::DenyDeviceSignIn {
            code: "BCDFGHJK".into(),
        },
        Request::Libraries,
        Request::Items {
            library: LibraryId::new(Namespace::Plex, "2").unwrap(),
            offset: 40,
            limit: 20,
            sort: None,
            filter: None,
        },
        Request::Item { id: id.clone() },
        Request::Search(SearchRequest {
            query: "alien 1979".into(),
            limit: 10,
            scope: SearchScope::Movies,
            kind: None,
            library: Some(LibraryId::new(Namespace::Plex, "2").unwrap()),
        }),
        Request::Search(SearchRequest {
            query: "keanu".into(),
            limit: 50,
            scope: SearchScope::All,
            kind: Some(SearchKind::People),
            library: None,
        }),
        Request::SetPlayFrom {
            title: id.clone(),
            from: Some("aaaaaaaaaaaaaaaa".into()),
        },
        Request::SetPlayFrom {
            title: id.clone(),
            from: None,
        },
        Request::PersonItems {
            person: PersonId::new(Namespace::Plex, "director-131768").unwrap(),
            offset: 0,
            limit: 50,
        },
        Request::Tracks { id },
        Request::WhoAmI,
        Request::Logout,
        Request::ListSessions,
        Request::StartPlayback {
            id: MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap(),
            selection: Some(Selection::default()),
            start_ms: Some(1_800_000),
            bitmap: BitmapSubtitles::Text,
            quality: Default::default(),
            display: None,
            capabilities: None,
            onward_share: None,
            source: None,
        },
        Request::StartPlayback {
            id: MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap(),
            selection: None,
            start_ms: None,
            bitmap: BitmapSubtitles::Auto,
            quality: Default::default(),
            display: None,
            capabilities: None,
            onward_share: None,
            source: None,
        },
        Request::StopPlayback {
            handle: crate::PlaybackHandle::from("h"),
        },
        Request::SetPin {
            pin: "4321".into(),
            proof: None,
        },
        Request::SetPin {
            pin: "4321".into(),
            proof: Some(PinProof::Pin { pin: "1234".into() }),
        },
        Request::ClearPin {
            proof: PinProof::Password {
                password: "correct horse".into(),
            },
        },
        Request::UnlockProfile { pin: "4321".into() },
        Request::ListDevices,
        Request::GetPlexLink,
        Request::SetPinRequired {
            device: None,
            required: false,
        },
        Request::ChangeSubtitle {
            handle: crate::PlaybackHandle::from("h"),
            subtitle: Some(2),
            bitmap: BitmapSubtitles::BurnIn,
            position_ms: 61_000,
            display: None,
            onward_share: None,
        },
        Request::ChangeAudio {
            handle: crate::PlaybackHandle::from("h"),
            audio: 1,
            bitmap: BitmapSubtitles::Auto,
            position_ms: 61_000,
            display: None,
            onward_share: None,
        },
        Request::ReadSubtitleSegment {
            handle: crate::PlaybackHandle::from("h"),
            n: 7,
        },
        Request::GetManifest {
            handle: crate::PlaybackHandle::from("h"),
            kind: crate::ManifestKind::Subtitles,
            variant: 0,
        },
        Request::SeekPlayback {
            handle: crate::PlaybackHandle::from("h"),
            position_ms: 600_000,
        },
        Request::GetManifest {
            handle: crate::PlaybackHandle::from("h"),
            kind: crate::ManifestKind::Media,
            variant: 0,
        },
        Request::GetTrackPreferences,
        Request::SetTrackPreferences {
            preferences: TrackPreferences::default(),
        },
        Request::SetTrackOverride {
            id: MediaId::new(Namespace::Plex, MediaKind::Episode, "12").unwrap(),
            selection: Selection {
                audio: Some(2),
                subtitle: None,
            },
        },
        Request::ClearTrackOverride {
            id: MediaId::new(Namespace::Plex, MediaKind::Episode, "12").unwrap(),
        },
        Request::UpdatePlaybackProgress {
            handle: crate::PlaybackHandle::from("handle"),
            sequence: 1,
            position_ms: 61_000,
        },
        Request::SavePosition {
            id: MediaId::new(Namespace::Plex, MediaKind::Episode, "70").unwrap(),
            position_ms: 149_858,
            ago_ms: None,
        },
        Request::SavePosition {
            id: MediaId::new(Namespace::Plex, MediaKind::Episode, "70").unwrap(),
            position_ms: 149_858,
            ago_ms: Some(90_000),
        },
        Request::MarkWatched {
            id: MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap(),
        },
        Request::MarkUnwatched {
            id: MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap(),
        },
        Request::HideFromContinueWatching {
            id: MediaId::new(Namespace::Plex, MediaKind::Episode, "70").unwrap(),
        },
        Request::UnhideFromContinueWatching {
            id: MediaId::new(Namespace::Plex, MediaKind::Episode, "70").unwrap(),
        },
        Request::Home,
        Request::ReadSubtitle {
            handle: crate::PlaybackHandle::from("h"),
            offset: 0,
            version: None,
        },
        Request::ReadSubtitle {
            handle: crate::PlaybackHandle::from("h"),
            offset: crate::SUBTITLE_CHUNK,
            version: Some(0x1234_5678_9abc_def0),
        },
        Request::PlaybackPlan {
            id: MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap(),
            selection: Some(Selection {
                audio: Some(1),
                subtitle: None,
            }),
            bitmap: BitmapSubtitles::BurnIn,
            display: None,
        },
        Request::IdentityRecord { user: p7_08_user() },
        Request::IdentityRecordByHandle { handle: [0x5a; 32] },
        Request::OfferPairing(p7_08_offer()),
        Request::FetchPairing {
            code: p7_08_offer().code,
        },
        Request::AnswerPairing {
            code: p7_08_offer().code,
            answer: p7_08_answer(),
        },
        Request::CollectPairing {
            code: p7_08_offer().code,
        },
    ]
}

/// Each request's kind is its variant's, by name, and no two variants
/// share one.
#[test]
fn every_request_has_its_own_kind() {
    let mut kinds = std::collections::HashMap::new();
    for request in requests() {
        let variant: String = format!("{request:?}")
            .chars()
            .take_while(char::is_ascii_alphanumeric)
            .collect();
        let kind = request.kind();
        assert_eq!(format!("{kind:?}"), variant);
        let named = kinds.entry(kind).or_insert_with(|| variant.clone());
        assert_eq!(*named, variant, "two variants of one kind");
    }
}

#[test]
fn every_request_round_trips() {
    for request in requests() {
        round_trip(RequestEnvelope {
            session: Some(SessionId::from("s")),
            request,
        });
    }
}

#[test]
fn every_reply_round_trips() {
    for reply in [
        Reply::ServerInfo(ServerInfo {
            name: "Home Media".into(),
            endpoint_id: "e9c1".repeat(16).parse().unwrap(),
            server_id: "mzxw6ytbojtg633c".parse().unwrap(),
            protocol_version: PROTOCOL_VERSION,
            server_version: "0.1.0".into(),
            auth_methods: vec![AuthMethod::Password],
            web_url: Some("https://media.example.org".into()),
            experimental: Vec::new(),
            features: crate::Features::empty(),
            invite_only: true,
        }),
        Reply::AuthMethods {
            methods: vec![AuthMethod::Password, AuthMethod::DeviceApproval],
        },
        Reply::PasskeyRegistrationBegun(creation()),
        Reply::Passkeys {
            passkeys: vec![
                PasskeyInfo {
                    id: "AQID".into(),
                    name: "Alice's iPhone".into(),
                    created_at: spoolframe_types::serde_time::unix_seconds::from_wire(1),
                    last_used_at: Some(spoolframe_types::serde_time::unix_seconds::from_wire(2)),
                    rp_id: "spoolframe.app".into(),
                    app: true,
                    usable_here: true,
                },
                PasskeyInfo {
                    id: "BAUG".into(),
                    name: "YubiKey".into(),
                    created_at: spoolframe_types::serde_time::unix_seconds::from_wire(3),
                    last_used_at: None,
                    rp_id: "media.example.org".into(),
                    app: false,
                    usable_here: false,
                },
            ],
        },
        Reply::Passkeys {
            passkeys: Vec::new(),
        },
        Reply::PasskeySignInBegun(PasskeySignInBegun {
            nonce: vec![7; 32],
            allow_credential_ids: vec![vec![1; 16], vec![2; 16]],
        }),
        Reply::PasskeySignInBegun(PasskeySignInBegun {
            nonce: vec![7; 32],
            allow_credential_ids: Vec::new(),
        }),
        Reply::Previews(crate::Previews {
            interval: std::time::Duration::from_millis(10_000),
            tile_width: 320,
            tile_height: 134,
            columns: 10,
            rows: 10,
            count: 150,
            sheets: vec![
                "preview:0f3a/0".parse().unwrap(),
                "preview:0f3a/1".parse().unwrap(),
            ],
        }),
        Reply::DeviceSignInStarted {
            request: "r".into(),
            code: "BCDFGHJK".into(),
            expires_in_ms: 300_000,
            web_url: Some("https://media.example.org/auth/device?code=BCDFGHJK".into()),
        },
        Reply::DeviceSignInStarted {
            request: "r".into(),
            code: "BCDFGHJK".into(),
            expires_in_ms: 300_000,
            web_url: None,
        },
        Reply::DeviceSignInPending,
        Reply::DeviceSignInRequest(crate::DeviceSignInRequest {
            device_name: Some("Living room TV".into()),
            client_name: "spoolframe-tvos".into(),
            platform: spoolframe_types::Platform::Tvos,
            requested_at: spoolframe_types::serde_time::unix_seconds::from_wire(1_790_000_000),
            remember: true,
            requested_from: Some(crate::DeviceAddress {
                address: "192.168.86.20".into(),
                network: crate::AddressNetwork::Local,
            }),
        }),
        Reply::DeviceSignInRequest(crate::DeviceSignInRequest {
            device_name: None,
            client_name: "spoolframe-tvos".into(),
            platform: spoolframe_types::Platform::Tvos,
            requested_at: spoolframe_types::serde_time::unix_seconds::from_wire(1_790_000_000),
            remember: false,
            requested_from: None,
        }),
        Reply::LoggedIn {
            session: SessionId::from("s"),
            remembered: false,
            password_change_required: true,
            already_granted: false,
        },
        Reply::LoggedIn {
            session: SessionId::from("s"),
            remembered: true,
            password_change_required: false,
            already_granted: true,
        },
        Reply::TrustedProfiles {
            profiles: vec![crate::TrustedProfile {
                user_id: "local:0192f1c4-5b6e-7a3d-9c41-2e8f7b6a5d4c".into(),
                username: "alice".into(),
                display_name: "Alice".into(),
                pin_required: true,
                pin_digits: Some(6),
                auto_login: false,
            }],
        },
        Reply::Pong,
        Reply::Libraries {
            libraries: vec![Library {
                id: LibraryId::new(Namespace::Plex, "2").unwrap(),
                title: "Movies".into(),
                kind: LibraryKind::Movies,
                server: None,
                sources: Vec::new(),
            }],
        },
        Reply::Items {
            items: vec![movie()],
            total: 770,
            unavailable: Vec::new(),
            unavailable_sources: Vec::new(),
        },
        Reply::Item {
            item: movie(),
            children: Vec::new(),
            markers: markers().into(),
            playlists: Vec::new(),
            liked: None,
            liked_children: Vec::new(),
            copies: None,
            show_type: None,
        },
        Reply::Item {
            item: movie(),
            children: Vec::new(),
            markers: spoolframe_types::Markers::default(),
            playlists: vec![crate::playlists::PlaylistRef {
                id: "0192f1c4-5b6e-7a3d-9c41-2e8f7b6a5d4c".into(),
                name: "Heists".into(),
                owner_kind: crate::playlists::PlaylistOwnerKind::SharedWithMe,
                builtin: None,
                owner_name: None,
                artwork: None,
            }],
            liked: None,
            liked_children: Vec::new(),
            copies: None,
            show_type: None,
        },
        Reply::Search(search_results()),
        Reply::SearchHits(search_results().map(hit)),
        Reply::Tracks(MediaTracks::default()),
        Reply::WhoAmI(WhoAmIReply {
            user: UserSummary {
                user_id: "local:0192f1c4-5b6e-7a3d-9c41-2e8f7b6a5d4c".into(),
                username: "alice".into(),
                display_name: "Alice".into(),
                role: spoolframe_types::Role::Consumer,
                locked: true,
                pin: Some(crate::PinState { digits: Some(6) }),
                portable: ties(),
            },
            can_leave: true,
        }),
        Reply::Devices {
            devices: vec![crate::DeviceInfo {
                endpoint_id: "ab".repeat(32).parse().unwrap(),
                name: Some("Living room TV".into()),
                platform: Some(spoolframe_types::Platform::Tvos),
                last_seen_at: spoolframe_types::serde_time::unix_seconds::from_wire(1_790_000_000),
                pin_required: true,
                trusted: true,
                auto_login: false,
                this_device: false,
            }],
        },
        Reply::PlexLink { link: None },
        Reply::PlexLink {
            link: Some(crate::PlexLink {
                username: Some("alice".into()),
                email: Some("alice@example.com".into()),
                by_config: false,
                linked_at: Some(spoolframe_types::serde_time::unix_seconds::from_wire(
                    1_790_000_000,
                )),
                last_sync: Some(crate::PlexSyncSummary {
                    at: 1_790_000_100,
                    libraries: 2,
                    pulled: 3,
                    pushed: 4,
                    skipped: 5,
                    failed: 0,
                }),
                syncing: true,
            }),
        },
        Reply::LoggedOut,
        Reply::Done,
        Reply::Confirmed,
        Reply::PlaybackSeeked { epoch: 1 },
        Reply::PlaybackChanged {
            plan: PlaybackPlan::Unsupported {
                reasons: Vec::new(),
            },
            size: 0,
            epoch: 3,
            wan: Some(false),
            seen_path: Some(crate::SeenPath::new(
                crate::SeenPathKind::Lan,
                Some("192.168.86.7:54983".parse().unwrap()),
                None,
            )),
        },
        Reply::Manifest {
            text: "#EXTM3U\n".into(),
        },
        Reply::Home(crate::HomeScreen {
            continue_watching: vec![movie()],
            next_up: Vec::new(),
            recently_added: vec![movie()],
            unavailable: Vec::new(),
            servers: Vec::new(),
        }),
        Reply::PlaybackStarted {
            handle: crate::PlaybackHandle::from("h"),
            plan: PlaybackPlan::Unsupported { reasons: vec![] },
            size: 12_345,
            epoch: 0,
            chosen: Some(ChosenTracks {
                selection: Selection {
                    audio: Some(2),
                    subtitle: Some(6),
                },
                audio: TrackReason::Preferences,
                subtitle: TrackReason::Override,
            }),
            markers: markers().into(),
            duration: None,
            wan: Some(true),
            seen_path: Some(crate::SeenPath::new(
                crate::SeenPathKind::Relay,
                None,
                Some("https://relay.example/".parse().unwrap()),
            )),
        },
        Reply::TrackPreferences(TrackPreferencesInfo {
            preferences: TrackPreferences::default(),
            ocr_offered: true,
            bitmap_in_effect: Some(spoolframe_types::BitmapPreference::IfNotSupported),
        }),
        Reply::Subtitle {
            format: SubtitleFormat::Srt,
            bytes: b"1\n00:00:01,000 --> 00:00:02,000\nHi\n".to_vec(),
        },
        Reply::SubtitleChunk {
            format: SubtitleFormat::Srt,
            bytes: b"1\n00:00:01,000 --> 00:00:02,000\nHi\n".to_vec(),
            total: 1_600_000,
            version: u64::MAX,
        },
        Reply::PlaybackPlan {
            plan: PlaybackPlan::Direct {
                container: Container::Matroska,
                video: Some(VideoCodec::Hevc),
                audio: Some(PlannedAudio {
                    index: 1,
                    codec: AudioCodec::Aac,
                }),
                subtitle: Some(PlannedSubtitle {
                    index: 0,
                    format: SubtitleFormat::Srt,
                    delivery: SubtitleDelivery::External,
                }),
                source_codec: None,
            },
            chosen: None,
        },
        Reply::Sessions {
            sessions: vec![SessionInfo {
                device_name: Some("Living room".into()),
                platform: Some(spoolframe_types::Platform::Linux),
                created_at: 1,
                last_used_at: 2,
                current: true,
            }],
        },
        Reply::IdentityRecord(crate::portable::IdentityRecord {
            user: p7_08_user(),
            genesis: None,
            state: None,
        }),
        Reply::PairingOffered(p7_08_offer()),
        Reply::PairingAnswered {
            answer: Some(p7_08_answer()),
        },
        Reply::PairingAnswered { answer: None },
    ] {
        // Its name is its variant's, as its Debug starts.
        let debug = format!("{reply:?}");
        assert!(
            debug.split([' ', '{', '(']).next() == Some(reply.name()),
            "{} for {debug}",
            reply.name()
        );
        round_trip(Response::Ok(reply));
    }
}

#[test]
fn every_error_round_trips() {
    for error in [
        Error::HandshakeRequired,
        Error::Unauthenticated,
        Error::Unsupported {
            request: "join_federation".into(),
        },
        Error::Malformed {
            message: "x".into(),
        },
        Error::NotFound {
            what: "plex:movie:1".into(),
        },
        Error::InvalidCredentials,
        Error::DeviceSignInDenied,
        Error::DeviceSignInExpired,
        Error::CannotPlay {
            reasons: vec!["audio 0: dts not supported".into()],
        },
        Error::PlaybackExpired,
        Error::RateLimited {
            retry_after_ms: 60_000,
        },
        Error::ReplyTooLarge { bytes: 1_600_000 },
        Error::Unavailable {
            message: "Plex is down".into(),
        },
        Error::NotSetUp,
        Error::NoPassword,
        Error::RecentSignInRequired,
        Error::LastSignInMethod,
        Error::PreviewsNotReady { done_percent: 7 },
        Error::NoPreviews,
        Error::Internal,
    ] {
        round_trip(Response::Err(error));
    }
}

#[test]
fn every_plan_kind_round_trips_phase_2_ones_included() {
    for plan in [
        // A remux: every stream copied.
        PlaybackPlan::Converted {
            delivery: Delivery::Progressive,
            container: Container::Mp4,
            video: Some(ConvertedVideo::Copy {
                codec: VideoCodec::Hevc,
                dolby_vision: false,
            }),
            audio: Some(ConvertedAudio {
                index: 0,
                action: AudioAction::Copy {
                    codec: AudioCodec::Eac3,
                },
            }),
            subtitle: None,
            ladder: Vec::new(),
            reasons: vec!["container: matroska not supported".into()],
            source_codec: None,
        },
        PlaybackPlan::Converted {
            delivery: Delivery::Hls,
            container: Container::Mp4,
            video: Some(ConvertedVideo::Encode {
                codec: VideoCodec::H264,
                height: 1080,
                max_bitrate: Some(8_000_000),
                tone_map: true,
            }),
            audio: Some(ConvertedAudio {
                index: 1,
                action: AudioAction::Encode {
                    codec: AudioCodec::Aac,
                    channels: 2,
                    bitrate: 192_000,
                },
            }),
            subtitle: Some(ConvertedSubtitle {
                index: 0,
                action: SubtitleAction::BurnIn {
                    format: SubtitleFormat::Pgs,
                },
            }),
            ladder: Vec::new(),
            reasons: vec!["subtitle 0: pgs cannot be shown; burned into the video".into()],
            source_codec: None,
        },
        PlaybackPlan::Converted {
            delivery: Delivery::Progressive,
            container: Container::Matroska,
            video: Some(ConvertedVideo::Copy {
                codec: VideoCodec::Hevc,
                dolby_vision: false,
            }),
            audio: None,
            subtitle: Some(ConvertedSubtitle {
                index: 2,
                action: SubtitleAction::Ocr {
                    from: SubtitleFormat::Pgs,
                    to: SubtitleFormat::Srt,
                },
            }),
            ladder: Vec::new(),
            reasons: vec!["subtitle 2: pgs read as text".into()],
            source_codec: None,
        },
        PlaybackPlan::Unsupported {
            reasons: vec!["audio 0: dts not supported".into()],
        },
    ] {
        round_trip(Response::Ok(Reply::PlaybackPlan { plan, chosen: None }));
    }
}

#[test]
fn plan_parts_from_a_newer_peer_decode_as_unknown() {
    // Over the wire's own encoding: a newer peer's CBOR.
    fn wire<T: DeserializeOwned>(value: serde_json::Value) -> T {
        codec::decode(&codec::encode(&value).unwrap()).unwrap()
    }
    let plan: PlaybackPlan = wire(serde_json::json!({"type": "dash_ladder", "rungs": 4}));
    assert_eq!(plan, PlaybackPlan::Unknown);
    let video: ConvertedVideo = wire(serde_json::json!({"type": "super_resolve"}));
    assert_eq!(video, ConvertedVideo::Unknown);
    let delivery: Delivery = wire(serde_json::json!("dash"));
    assert_eq!(delivery, Delivery::Unknown);
}

/// A rung's `video` is `null` for the plan's own (a ladder of encodes),
/// and a remux ladder's lower rung names its own. It is sent either way.
#[test]
fn a_rung_says_its_video_or_null() {
    assert_each_required(
        &crate::playback::Rung {
            height: 720,
            max_bitrate: 3_000_000,
            video: None,
        },
        &["video"],
    );
    assert_each_required(
        &ConvertedVideo::Copy {
            codec: spoolframe_types::VideoCodec::Hevc,
            dolby_vision: false,
        },
        &["dolby_vision"],
    );
    round_trip(crate::playback::Rung {
        height: 720,
        max_bitrate: 3_000_000,
        video: None,
    });
    round_trip(crate::playback::Rung {
        height: 720,
        max_bitrate: 3_000_000,
        video: Some(ConvertedVideo::Encode {
            codec: spoolframe_types::VideoCodec::H264,
            height: 720,
            max_bitrate: Some(3_000_000),
            tone_map: false,
        }),
    });
}

#[test]
fn artwork_messages_round_trip() {
    round_trip(crate::ArtworkRequest {
        session: SessionId::from("s"),
        id: spoolframe_types::ArtworkId::new(Namespace::Plex, "/library/metadata/1/thumb/2")
            .unwrap(),
        size: crate::ArtworkSize::Medium,
    });
    round_trip(crate::ArtworkResponse::Ok(crate::ArtworkReply {
        content_type: "image/jpeg".into(),
        length: 1234,
        etag: "abc".into(),
        faces: None,
    }));
    round_trip(crate::ArtworkResponse::Err(Error::Unauthenticated));
}

mod smart_crop {
    use crate::ArtworkFace;
    use crate::resource::{ResourceMetadata, ResourceResponse};

    use super::*;

    fn ready(faces: Option<Vec<ArtworkFace>>) -> ResourceResponse {
        ResourceResponse::Ready {
            length: 9,
            metadata: ResourceMetadata::Artwork {
                content_type: "image/jpeg".into(),
                etag: "e".into(),
                faces,
            },
        }
    }

    #[test]
    fn faces_cross_the_wire_and_none_found_is_not_not_scanned() {
        let face = ArtworkFace {
            left: 0.1,
            right: 0.2,
            top: 0.3,
            bottom: 0.4,
            eyes: 0.35,
        };
        round_trip(ready(Some(vec![face])));
        round_trip(ready(Some(Vec::new())));
        round_trip(ready(None));
    }

    /// A peer without the feature sees what it saw before there was one.
    #[test]
    fn without_faces_the_reply_is_as_it_was() {
        assert_eq!(
            serde_json::to_value(ready(None)).unwrap(),
            serde_json::json!({
                "type": "ready",
                "length": 9,
                "metadata": {"type": "artwork", "content_type": "image/jpeg", "etag": "e"},
            })
        );
    }

    /// An SDK with the field reads a server without it.
    #[test]
    fn a_reply_of_an_older_server_has_no_faces() {
        #[derive(serde::Serialize)]
        struct Older<'a> {
            r#type: &'a str,
            content_type: &'a str,
            etag: &'a str,
        }
        let mut bytes = Vec::new();
        let older = Older {
            r#type: "artwork",
            content_type: "image/jpeg",
            etag: "e",
        };
        ciborium::into_writer(&older, &mut bytes).unwrap();
        let read: ResourceMetadata = ciborium::from_reader(bytes.as_slice()).unwrap();
        let ResourceMetadata::Artwork { faces, .. } = read else {
            panic!("{read:?}");
        };
        assert_eq!(faces, None);
    }
}

#[test]
fn an_artwork_size_from_a_newer_client_is_unknown() {
    #[derive(serde::Serialize)]
    #[serde(rename_all = "snake_case")]
    enum Newer {
        Huge,
    }
    let bytes = codec::encode(&Newer::Huge).unwrap();
    assert_eq!(
        codec::decode::<crate::ArtworkSize>(&bytes).unwrap(),
        crate::ArtworkSize::Unknown
    );
}

#[test]
fn media_reads_round_trip() {
    round_trip(crate::MediaRead {
        session: SessionId::from("s"),
        handle: crate::PlaybackHandle::from("h"),
        offset: 1 << 30,
        length: crate::MAX_READ,
        epoch: 2,
        segment: Some(14),
        variant: 0,
    });
    round_trip(crate::MediaReadResponse::Ok(crate::MediaReadReply {
        sent: 4096,
        size: 1 << 33,
        complete: false,
        epoch: 2,
    }));
    for error in [
        Error::PlaybackExpired,
        Error::PlaybackStopped,
        Error::Busy,
        Error::PlaybackFailed {
            reason: "Invalid data found when processing input".into(),
        },
        Error::PlaybackRestarted { epoch: 3 },
        Error::SubtitleNotReady { done_percent: 42 },
        Error::SubtitleChanged,
        Error::ProfileLocked,
        Error::NotSetUp,
    ] {
        round_trip(crate::MediaReadResponse::Err(error));
    }
}

/// A reply from a server before P2-04 has neither `complete` nor `epoch`.
/// It was once read as direct play; since PX-15 it is refused.
#[test]
fn an_older_server_s_read_reply_does_not_decode() {
    #[derive(Serialize)]
    struct OldReply {
        sent: u64,
        size: u64,
    }
    let bytes = codec::encode(&OldReply { sent: 10, size: 20 }).unwrap();
    let error = codec::decode::<crate::MediaReadReply>(&bytes).unwrap_err();
    assert!(error.to_string().contains("missing field"), "{error}");
}

#[test]
fn subtitle_bytes_are_a_cbor_byte_string() {
    let segment = Reply::Subtitle {
        format: SubtitleFormat::Srt,
        bytes: vec![0xAB; 100],
    };
    let chunk = Reply::SubtitleChunk {
        format: SubtitleFormat::Srt,
        bytes: vec![0xAB; 100],
        total: 100,
        version: 1,
    };
    // A byte string is about as long as its bytes; an array of integers
    // would take about two bytes each.
    for reply in [segment, chunk] {
        assert!(codec::encode(&reply).unwrap().len() < 170);
    }
}

fn creation() -> PasskeyRegistrationBegun {
    PasskeyRegistrationBegun {
        nonce: vec![7; 32],
        user_id: vec![9; 16],
        user_name: "alice on Home Media".into(),
        display_name: "Alice on Home Media".into(),
        exclude_credential_ids: vec![vec![1; 16]],
    }
}

fn made() -> FinishPasskeyRegistration {
    FinishPasskeyRegistration {
        credential_id: vec![1; 16],
        attestation_object: vec![0xA3; 64],
        client_data_json: b"{}".to_vec(),
        name: "Alice's iPhone".into(),
    }
}

fn signed() -> FinishPasskeySignIn {
    FinishPasskeySignIn {
        credential_id: vec![1; 16],
        authenticator_data: vec![0x49; 37],
        client_data_json: b"{}".to_vec(),
        signature: vec![0x30; 70],
        user_handle: Some(vec![9; 16]),
    }
}

/// [`signed`] by an authenticator that gave no user handle.
fn unhandled() -> FinishPasskeySignIn {
    FinishPasskeySignIn {
        user_handle: None,
        ..signed()
    }
}

/// The `user_handle` of `signed`, as its CBOR map has it.
fn cbor_user_handle(signed: &FinishPasskeySignIn) -> Option<ciborium::Value> {
    let bytes = codec::encode(signed).unwrap();
    let value: ciborium::Value = ciborium::from_reader(bytes.as_slice()).unwrap();
    value
        .into_map()
        .unwrap()
        .into_iter()
        .find(|(key, _)| key.as_text() == Some("user_handle"))
        .map(|(_, value)| value)
}

/// `FinishPasskeySignIn` as revision 4 sent it before `user_handle` was
/// an `Option`: always bytes, empty for none.
#[derive(Serialize)]
struct BytesHandleSignIn {
    #[serde(with = "serde_bytes")]
    credential_id: Vec<u8>,
    #[serde(with = "serde_bytes")]
    authenticator_data: Vec<u8>,
    #[serde(with = "serde_bytes")]
    client_data_json: Vec<u8>,
    #[serde(with = "serde_bytes")]
    signature: Vec<u8>,
    #[serde(with = "serde_bytes")]
    user_handle: Vec<u8>,
}

impl BytesHandleSignIn {
    fn of(signed: FinishPasskeySignIn, user_handle: Vec<u8>) -> Self {
        Self {
            credential_id: signed.credential_id,
            authenticator_data: signed.authenticator_data,
            client_data_json: signed.client_data_json,
            signature: signed.signature,
            user_handle,
        }
    }
}

/// A handle goes as a CBOR byte string, as it did when it was not an
/// `Option`.
#[test]
fn a_user_handle_is_a_cbor_byte_string() {
    assert_eq!(
        cbor_user_handle(&signed()),
        Some(ciborium::Value::Bytes(vec![9; 16]))
    );
    assert_eq!(
        codec::encode(&signed()).unwrap(),
        codec::encode(&BytesHandleSignIn::of(signed(), vec![9; 16])).unwrap()
    );
}

/// No handle is sent as an explicit null, never left out.
#[test]
fn no_user_handle_is_an_explicit_null() {
    assert_eq!(cbor_user_handle(&unhandled()), Some(ciborium::Value::Null));
}

/// A message without the field is not one with no handle: the field is
/// required, as every other field of it.
#[test]
fn a_sign_in_that_leaves_the_user_handle_out_does_not_decode() {
    #[derive(Serialize)]
    struct NoHandleField {
        #[serde(with = "serde_bytes")]
        credential_id: Vec<u8>,
        #[serde(with = "serde_bytes")]
        authenticator_data: Vec<u8>,
        #[serde(with = "serde_bytes")]
        client_data_json: Vec<u8>,
        #[serde(with = "serde_bytes")]
        signature: Vec<u8>,
    }
    let signed = signed();
    let bytes = codec::encode(&NoHandleField {
        credential_id: signed.credential_id,
        authenticator_data: signed.authenticator_data,
        client_data_json: signed.client_data_json,
        signature: signed.signature,
    })
    .unwrap();
    assert!(codec::decode::<FinishPasskeySignIn>(&bytes).is_err());
}

/// `ServerInfo` with its key and server id typed is on the wire what it
/// was with both as text.
#[test]
fn server_info_s_typed_ids_encode_as_the_strings_did() {
    #[derive(serde::Deserialize, Serialize, Debug, Clone, PartialEq)]
    struct Old {
        name: String,
        endpoint_id: String,
        server_id: String,
        protocol_version: u32,
        server_version: String,
        auth_methods: Vec<AuthMethod>,
        web_url: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        experimental: Vec<String>,
        #[serde(
            default,
            with = "crate::features::names",
            skip_serializing_if = "crate::Features::is_empty"
        )]
        features: crate::Features,
        invite_only: bool,
    }
    let new = ServerInfo {
        name: "Home Media".into(),
        endpoint_id: "e9c1".repeat(16).parse().unwrap(),
        server_id: "mzxw6ytbojtg633c".parse().unwrap(),
        protocol_version: PROTOCOL_VERSION,
        server_version: "0.22.0".into(),
        auth_methods: vec![AuthMethod::Password],
        web_url: Some("https://media.example.org".into()),
        experimental: vec!["federation".into()],
        features: crate::Features::empty(),
        invite_only: true,
    };
    let old = Old {
        name: new.name.clone(),
        endpoint_id: "e9c1".repeat(16),
        server_id: "mzxw6ytbojtg633c".into(),
        protocol_version: PROTOCOL_VERSION,
        server_version: new.server_version.clone(),
        auth_methods: new.auth_methods.clone(),
        web_url: new.web_url.clone(),
        experimental: new.experimental.clone(),
        features: crate::Features::empty(),
        invite_only: true,
    };
    codec::same_wire(&old, &new);
    // A server id that is not one, or a key that is not 64 hex digits,
    // fails the whole answer: the client refuses it (`connection.rs`).
    for bad in [
        Old {
            server_id: "MZXW6YTBOJTG633C".into(),
            ..old.clone()
        },
        Old {
            endpoint_id: "e9c1".into(),
            ..old
        },
    ] {
        assert!(codec::decode::<ServerInfo>(&codec::encode(&bad).unwrap()).is_err());
    }
}

/// `Reply::TieChallenge`'s key is the byte string `serde_bytes` wrote.
#[test]
fn a_tie_challenge_s_typed_key_encodes_as_the_bytes_did() {
    #[derive(serde::Deserialize, Serialize, Debug, PartialEq)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum Old {
        TieChallenge {
            #[serde(with = "serde_bytes")]
            nonce: [u8; 32],
            #[serde(with = "serde_bytes")]
            server: [u8; 32],
            expires_in_secs: u64,
        },
    }
    codec::same_wire(
        &Old::TieChallenge {
            nonce: [0xa5; 32],
            server: [0x5a; 32],
            expires_in_secs: 300,
        },
        &Reply::TieChallenge {
            nonce: [0xa5; 32],
            server: crate::EndpointKey::from_bytes([0x5a; 32]),
            expires_in_secs: 300,
        },
    );
}

/// A revision-4 server's `ServerInfo` has no `server_id`; it does not
/// decode, so no client takes another relying party for a missing one.
#[test]
fn server_info_without_a_server_id_does_not_decode() {
    let mut value = ciborium::Value::serialized(&ServerInfo {
        name: "Home Media".into(),
        endpoint_id: "e9c1".repeat(16).parse().unwrap(),
        server_id: "mzxw6ytbojtg633c".parse().unwrap(),
        protocol_version: 4,
        server_version: "0.1.0".into(),
        auth_methods: vec![AuthMethod::Password],
        web_url: None,
        experimental: Vec::new(),
        features: crate::Features::empty(),
        invite_only: true,
    })
    .unwrap();
    let ciborium::Value::Map(fields) = &mut value else {
        panic!("{value:?}");
    };
    fields.retain(|(key, _)| key.as_text() != Some("server_id"));
    let bytes = codec::encode(&value).unwrap();
    assert!(codec::decode::<ServerInfo>(&bytes).is_err());
}

fn invite_only_info(invite_only: bool) -> ServerInfo {
    ServerInfo {
        name: "Home Media".into(),
        endpoint_id: "e9c1".repeat(16).parse().unwrap(),
        server_id: "mzxw6ytbojtg633c".parse().unwrap(),
        protocol_version: PROTOCOL_VERSION,
        server_version: "0.14.3".into(),
        auth_methods: vec![AuthMethod::Password],
        web_url: None,
        experimental: Vec::new(),
        features: crate::Features::empty(),
        invite_only,
    }
}

/// Both answers survive the wire, so a server with open sign-up (none
/// yet) is not taken for invite-only.
#[test]
fn server_info_round_trips_whether_or_not_it_is_invite_only() {
    round_trip(Reply::ServerInfo(invite_only_info(true)));
    round_trip(Reply::ServerInfo(invite_only_info(false)));
}

/// `ServerInfo` without `invite_only`, as a server before the reset to
/// revision 1 could send it, is refused: nothing is assumed.
#[test]
fn a_server_info_without_invite_only_is_refused() {
    assert_each_required(&invite_only_info(false), &["invite_only"]);
}

/// An older client's empty handle is `Some` of nothing, for the server
/// to refuse, not `None`: an older client's bytes still decode.
#[test]
fn an_older_client_s_empty_user_handle_decodes_as_some_empty() {
    let bytes = codec::encode(&BytesHandleSignIn::of(signed(), Vec::new())).unwrap();
    assert_eq!(
        codec::decode::<FinishPasskeySignIn>(&bytes).unwrap(),
        FinishPasskeySignIn {
            user_handle: Some(Vec::new()),
            ..signed()
        }
    );
}

/// Passkey bytes go as CBOR byte strings, lists of them too: an app's
/// platform API gives raw bytes, and arrays of integers would double them.
#[test]
fn passkey_bytes_are_cbor_byte_strings() {
    let ids = vec![vec![0xAB; 100]; 3];
    let request = Reply::PasskeySignInBegun(PasskeySignInBegun {
        nonce: vec![0xAB; 100],
        allow_credential_ids: ids.clone(),
    });
    assert!(codec::encode(&request).unwrap().len() < 470);
    let creation = Reply::PasskeyRegistrationBegun(PasskeyRegistrationBegun {
        exclude_credential_ids: ids,
        ..creation()
    });
    assert!(codec::encode(&creation).unwrap().len() < 600);
    let signed = Request::FinishPasskeySignIn {
        signed: FinishPasskeySignIn {
            authenticator_data: vec![0xAB; 100],
            client_data_json: vec![0xAB; 100],
            signature: vec![0xAB; 100],
            ..signed()
        },
        remember: true,
    };
    assert!(codec::encode(&signed).unwrap().len() < 500);
}

#[test]
fn events_round_trip() {
    round_trip(Event::ShuttingDown);
    round_trip(server_addresses_event());
    round_trip(Event::ServerAddresses {
        addrs: Vec::new(),
        relays: Vec::new(),
        lookup: None,
    });
}

fn server_addresses_event() -> Event {
    Event::ServerAddresses {
        addrs: vec![
            "10.10.0.2:4433".parse().unwrap(),
            "[2001:db8::1]:4433".parse().unwrap(),
        ],
        relays: vec!["https://relay.example.net./".into()],
        lookup: Some("https://dns.iroh.link/pkarr".into()),
    }
}

/// The addresses a signed-in device is pushed (PX-12) go as text, as the
/// rest of the protocol's addresses do, and the relays as their URLs.
#[test]
fn the_server_addresses_event_goes_as_text() {
    assert_eq!(
        serde_json::to_value(server_addresses_event()).unwrap(),
        serde_json::json!({
            "type": "server_addresses",
            "addrs": ["10.10.0.2:4433", "[2001:db8::1]:4433"],
            "relays": ["https://relay.example.net./"],
            "lookup": "https://dns.iroh.link/pkarr",
        })
    );
    let bad: Result<Event, _> = serde_json::from_value(serde_json::json!({
        "type": "server_addresses", "addrs": ["nimble.local:4433"], "relays": [], "lookup": null
    }));
    assert!(bad.is_err(), "{bad:?}");
}

/// No field may be left out: an empty list is sent as empty, no lookup
/// as `null`.
#[test]
fn the_server_addresses_event_missing_a_field_is_refused() {
    assert_each_required(&server_addresses_event(), &["addrs", "relays", "lookup"]);
}

/// What a newer peer might send.
mod newer {
    use serde::Serialize;

    #[derive(Serialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum Request {
        JoinFederation { code: String },
    }

    #[derive(Serialize)]
    pub struct Envelope {
        pub session: Option<String>,
        pub request: Request,
    }

    #[derive(Serialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum Error {
        PairingExpired { at: u64 },
    }

    #[derive(Serialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum Event {
        WatchStateChanged { id: String },
    }

    #[derive(Serialize)]
    pub struct Hello {
        pub protocol_version: u32,
        pub client_name: String,
        pub client_version: String,
        /// A platform this build has never heard of.
        pub platform: String,
        pub device_name: Option<String>,
        pub capabilities: Option<spoolframe_types::ClientCapabilities>,
        /// A field this build has never heard of.
        pub screen_inches: u32,
    }
}

#[test]
fn an_unknown_request_decodes_as_unknown_and_can_be_named() {
    let bytes = codec::encode(&newer::Envelope {
        session: None,
        request: newer::Request::JoinFederation { code: "abc".into() },
    })
    .unwrap();
    let envelope: RequestEnvelope = codec::decode(&bytes).unwrap();
    assert_eq!(envelope.request, Request::Unknown);
    assert_eq!(
        codec::request_type(&bytes).as_deref(),
        Some("join_federation")
    );
}

#[test]
fn an_unknown_error_decodes_as_unknown() {
    let bytes = codec::encode(&newer::Error::PairingExpired { at: 1 }).unwrap();
    assert_eq!(codec::decode::<Error>(&bytes).unwrap(), Error::Unknown);
}

#[test]
fn an_unknown_event_decodes_as_unknown() {
    let bytes = codec::encode(&newer::Event::WatchStateChanged { id: "x".into() }).unwrap();
    assert_eq!(codec::decode::<Event>(&bytes).unwrap(), Event::Unknown);
}

/// PX-51: `LikedChanged` goes as `liked_changed`, with no fields; a peer
/// without it reads it as any event it does not know.
#[test]
fn liked_changed_has_its_wire_name() {
    round_trip(Event::LikedChanged);
    let value: ciborium::Value =
        ciborium::from_reader(codec::encode(&Event::LikedChanged).unwrap().as_slice()).unwrap();
    assert_eq!(
        value,
        ciborium::Value::Map(vec![("type".into(), "liked_changed".into())])
    );
}

/// The profile events go by their wire names.
#[test]
fn profile_events_have_their_wire_names() {
    let removed = Event::ProfileRemoved { user: "u1".into() };
    let pin = Event::PinChanged {
        user: "u1".into(),
        required: true,
    };
    round_trip(removed.clone());
    round_trip(pin.clone());
    let value: ciborium::Value =
        ciborium::from_reader(codec::encode(&pin).unwrap().as_slice()).unwrap();
    assert_eq!(
        value,
        ciborium::Value::Map(vec![
            ("type".into(), "pin_changed".into()),
            ("user".into(), "u1".into()),
            ("required".into(), true.into()),
        ])
    );
}

#[test]
fn a_field_added_by_a_newer_client_is_ignored() {
    let bytes = codec::encode(&newer::Hello {
        protocol_version: 2,
        client_name: "next".into(),
        client_version: "9".into(),
        platform: "vision_os".into(),
        device_name: None,
        capabilities: None,
        screen_inches: 65,
    })
    .unwrap();
    let hello: Hello = codec::decode(&bytes).unwrap();
    assert_eq!(hello.protocol_version, 2);
    assert_eq!(hello.platform, spoolframe_types::Platform::Unknown);
}

#[test]
fn a_search_is_flat_on_the_wire() {
    let request = Request::Search(SearchRequest {
        query: "dune 2021".into(),
        limit: 6,
        scope: SearchScope::Music,
        kind: Some(SearchKind::Artists),
        library: None,
    });
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        serde_json::json!({
            "type": "search",
            "query": "dune 2021",
            "limit": 6,
            "scope": "music",
            "kind": "artists",
            "library": null,
        })
    );
    let reply = serde_json::to_value(Reply::Search(search_results())).unwrap();
    assert_eq!(reply["type"], "search");
    assert_eq!(reply["year"], 1979);
    assert_eq!(reply["groups"][0]["kind"], "people");
    assert_eq!(reply["groups"][0]["people"][0]["id"], "plex:actor-134469");
    assert_eq!(reply["groups"][1]["hidden"], 3);
    assert_eq!(reply["counts"]["shows"], serde_json::Value::Null);
    assert_eq!(reply["top"]["item"]["kind"], "movie");
    assert_eq!(reply["groups"][1]["total"], 3);
    assert_eq!(reply["groups"][0]["total"], serde_json::Value::Null);
}

#[test]
fn a_person_at_the_top_is_tagged_person_on_the_wire() {
    let keanu = Person {
        id: PersonId::new(Namespace::Plex, "actor-134469").unwrap(),
        name: "Keanu Reeves".into(),
        role: PersonRole::Actor,
        count: Some(9),
    };
    let top: TopResult = TopResult::Person(keanu);
    let json = serde_json::to_value(&top).unwrap();
    assert_eq!(json["person"]["name"], "Keanu Reeves");
    assert_eq!(json["person"]["id"], "plex:actor-134469");
    round_trip(top);
}

#[test]
fn request_types_are_snake_case() {
    let bytes = codec::encode(&RequestEnvelope {
        session: None,
        request: Request::AuthMethods,
    })
    .unwrap();
    assert_eq!(codec::request_type(&bytes).as_deref(), Some("auth_methods"));
}

#[test]
fn only_hello_auth_methods_logins_and_ping_are_pre_auth() {
    assert!(Request::Hello(hello()).is_pre_auth());
    assert!(Request::Ping.is_pre_auth());
    assert!(Request::BeginDeviceSignIn { remember: true }.is_pre_auth());
    // A passkey signs in (P3-19); only a session makes one.
    assert!(Request::BeginPasskeySignIn { username: None }.is_pre_auth());
    assert!(
        Request::FinishPasskeySignIn {
            signed: signed(),
            remember: false
        }
        .is_pre_auth()
    );
    assert!(!Request::BeginPasskeyRegistration.is_pre_auth());
    assert!(!Request::FinishPasskeyRegistration(made()).is_pre_auth());
    assert!(!Request::ListPasskeys.is_pre_auth());
    assert!(!Request::RemovePasskey { id: "AQID".into() }.is_pre_auth());
    // Confirming is the session user's: there is no one to confirm without
    // one.
    assert!(
        !Request::ConfirmPassword(ConfirmPassword {
            password: "hunter2".into()
        })
        .is_pre_auth()
    );
    assert!(!Request::BeginConfirmPasskey.is_pre_auth());
    assert!(!Request::FinishConfirmPasskey(signed()).is_pre_auth());
    assert!(
        Request::AwaitDeviceSignIn {
            request: "r".into()
        }
        .is_pre_auth()
    );
    // Approving signs someone in: only a session may.
    assert!(
        !Request::ApproveDeviceSignIn {
            code: "BCDFGHJK".into(),
            remember: true,
        }
        .is_pre_auth()
    );
    // A trusted device whose sessions ended has none to send (P4-01).
    assert!(Request::TrustedProfiles.is_pre_auth());
    assert!(
        Request::ResumeProfile {
            user_id: "local:x".into()
        }
        .is_pre_auth()
    );
    // Trusting is the session user's.
    assert!(
        !Request::SetDeviceTrust {
            device: None,
            trusted: true,
            auto_login: false,
        }
        .is_pre_auth()
    );
    // Pairing through a server, and an identity's record (P7-08): devices
    // with no session do both.
    assert!(Request::IdentityRecord { user: p7_08_user() }.is_pre_auth());
    assert!(Request::IdentityRecordByHandle { handle: [0x5a; 32] }.is_pre_auth());
    assert!(Request::OfferPairing(p7_08_offer()).is_pre_auth());
    assert!(
        Request::CollectPairing {
            code: p7_08_offer().code
        }
        .is_pre_auth()
    );
    assert!(!Request::Libraries.is_pre_auth());
    assert!(!Request::WhoAmI.is_pre_auth());
    assert!(!Request::Unknown.is_pre_auth());
}

#[test]
fn credentials_stay_out_of_debug_output() {
    let login = LoginPassword {
        username: "alice".into(),
        password: "hunter2".into(),
        remember: true,
    };
    assert!(!format!("{login:?}").contains("hunter2"));
    assert!(!format!("{:?}", SessionId::from("tok3n")).contains("tok3n"));
    let clear = Request::ClearPin {
        proof: PinProof::Password {
            password: "hunter2".into(),
        },
    };
    assert!(!format!("{clear:?}").contains("hunter2"));
    let change = Request::SetPin {
        pin: "2468".into(),
        proof: Some(PinProof::Pin { pin: "1357".into() }),
    };
    assert!(!format!("{change:?}").contains("1357"));
    let confirm = Request::ConfirmPassword(ConfirmPassword {
        password: "hunter2".into(),
    });
    assert!(!format!("{confirm:?}").contains("hunter2"));
}

/// A device sign-in's code and request id sign a device in, as a password
/// does: no `Debug` output of a request or a reply prints them, nor the
/// approval link that holds the code. The rest still shows.
#[test]
fn device_sign_in_codes_stay_out_of_debug_output() {
    let shown = [
        format!(
            "{:?}",
            Reply::DeviceSignInStarted {
                request: "req-s3cret".into(),
                code: "BCDFGHJK".into(),
                expires_in_ms: 300_000,
                web_url: Some("https://media.example.org/auth/device?code=BCDFGHJK".into()),
            }
        ),
        format!(
            "{:?}",
            Reply::DeviceSignInOffered {
                request: "req-s3cret".into(),
                expires_in_ms: 300_000,
            }
        ),
        format!(
            "{:?}",
            Request::AwaitDeviceSignIn {
                request: "req-s3cret".into()
            }
        ),
        format!(
            "{:?}",
            Request::LookupDeviceSignIn {
                code: "BCDFGHJK".into()
            }
        ),
        format!(
            "{:?}",
            Request::ApproveDeviceSignIn {
                code: "BCDFGHJK".into(),
                remember: true,
            }
        ),
        format!(
            "{:?}",
            Request::DenyDeviceSignIn {
                code: "BCDFGHJK".into()
            }
        ),
    ];
    for shown in &shown {
        assert!(
            !shown.contains("BCDFGHJK") && !shown.contains("req-s3cret"),
            "{shown}"
        );
    }
    assert!(shown[0].contains("expires_in_ms: 300000"), "{}", shown[0]);
    assert!(
        shown[0].contains("web_url: Some(\"<hidden>\")"),
        "{}",
        shown[0]
    );
}

/// What the Apple and Linux apps encode by hand must not drift: the tags
/// and the password's field name.
#[test]
fn confirm_requests_have_their_wire_names() {
    let encoded = |request: Request| {
        codec::encode(&RequestEnvelope {
            session: None,
            request,
        })
        .unwrap()
    };
    let password = encoded(Request::ConfirmPassword(ConfirmPassword {
        password: "hunter2".into(),
    }));
    assert_eq!(
        codec::request_type(&password).as_deref(),
        Some("confirm_password")
    );
    let value: ciborium::Value = ciborium::from_reader(password.as_slice()).unwrap();
    let request = value
        .as_map()
        .and_then(|m| m.iter().find(|(k, _)| k.as_text() == Some("request")))
        .map(|(_, v)| v.clone())
        .unwrap();
    let field = request
        .as_map()
        .and_then(|m| m.iter().find(|(k, _)| k.as_text() == Some("password")))
        .and_then(|(_, v)| v.as_text().map(str::to_owned));
    assert_eq!(field.as_deref(), Some("hunter2"));
    assert_eq!(
        codec::request_type(&encoded(Request::BeginConfirmPasskey)).as_deref(),
        Some("begin_confirm_passkey")
    );
    assert_eq!(
        codec::request_type(&encoded(Request::FinishConfirmPasskey(signed()))).as_deref(),
        Some("finish_confirm_passkey")
    );
}

/// Confirming may count a failure or use up a challenge: a transport retry
/// must not send it again on its own.
#[test]
fn confirm_requests_are_not_retried() {
    use crate::policy::retry_safe;
    assert!(!retry_safe(&Request::ConfirmPassword(ConfirmPassword {
        password: "hunter2".into(),
    })));
    assert!(!retry_safe(&Request::BeginConfirmPasskey));
    assert!(!retry_safe(&Request::FinishConfirmPasskey(signed())));
}

#[tokio::test]
async fn frames_round_trip_over_a_stream() {
    let (mut a, mut b) = tokio::io::duplex(64);
    let writer = tokio::spawn(async move {
        codec::write_frame(&mut a, &Request::Ping).await.unwrap();
        codec::write_frame(&mut a, &Event::ShuttingDown)
            .await
            .unwrap();
    });
    assert_eq!(
        codec::read_frame::<_, Request>(&mut b).await.unwrap(),
        Request::Ping
    );
    assert_eq!(
        codec::read_frame::<_, Event>(&mut b).await.unwrap(),
        Event::ShuttingDown
    );
    writer.await.unwrap();
}

#[tokio::test]
async fn an_oversized_frame_is_refused_before_it_is_read() {
    let mut bytes = (MAX_FRAME + 1).to_be_bytes().to_vec();
    bytes.extend_from_slice(b"no payload follows");
    let err = codec::read_frame_bytes(&mut bytes.as_slice())
        .await
        .unwrap_err();
    assert!(matches!(err, CodecError::TooLarge { .. }), "{err}");
}

/// A client from before P2-03 and P2-07 sends `StartPlayback` with no
/// `start_ms` or `bitmap`. It was once read with their defaults; since
/// PX-15 it is refused.
#[test]
fn an_older_client_s_start_playback_does_not_decode() {
    #[derive(Serialize)]
    struct OldStart {
        #[serde(rename = "type")]
        kind: &'static str,
        id: &'static str,
        selection: Selection,
    }
    #[derive(Serialize)]
    struct Envelope {
        session: Option<SessionId>,
        request: OldStart,
    }
    let bytes = codec::encode(&Envelope {
        session: None,
        request: OldStart {
            kind: "start_playback",
            id: "plex:movie:1",
            selection: Selection::default(),
        },
    })
    .unwrap();
    let error = codec::decode::<RequestEnvelope>(&bytes).unwrap_err();
    assert!(error.to_string().contains("missing field"), "{error}");
}

/// A revision 14 client from before the display field (build 32) sends
/// `StartPlayback` without `display`: read as `None`, Hello's capabilities
/// (PGPU-06), not refused.
#[test]
fn a_start_playback_without_a_display_decodes_as_none() {
    #[derive(Serialize)]
    struct Start {
        #[serde(rename = "type")]
        kind: &'static str,
        id: &'static str,
        selection: Option<Selection>,
        start_ms: Option<u64>,
        bitmap: BitmapSubtitles,
        quality: Quality,
    }
    #[derive(Serialize)]
    struct Envelope {
        session: Option<SessionId>,
        request: Start,
    }
    let bytes = codec::encode(&Envelope {
        session: None,
        request: Start {
            kind: "start_playback",
            id: "plex:movie:1",
            selection: None,
            start_ms: None,
            bitmap: BitmapSubtitles::Auto,
            quality: Quality::Original,
        },
    })
    .unwrap();
    let envelope = codec::decode::<RequestEnvelope>(&bytes).unwrap();
    assert!(
        matches!(
            envelope.request,
            Request::StartPlayback {
                display: None,
                capabilities: None,
                ..
            }
        ),
        "{:?}",
        envelope.request
    );
}

/// A start's capabilities in place of Hello's (P8-04) are read back; one
/// without them is written as before, with no such key.
#[test]
fn a_start_playback_s_capabilities_round_trip_and_are_left_out_when_none() {
    let start = |capabilities| Request::StartPlayback {
        id: MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap(),
        selection: None,
        start_ms: None,
        bitmap: BitmapSubtitles::Auto,
        quality: Quality::Original,
        display: None,
        capabilities,
        onward_share: None,
        source: None,
    };
    let caps = spoolframe_types::ClientCapabilities {
        max_bitrate: Some(4_000_000),
        ..Default::default()
    };
    let decoded: Request =
        codec::decode(&codec::encode(&start(Some(caps.clone()))).unwrap()).unwrap();
    assert!(
        matches!(&decoded, Request::StartPlayback { capabilities: Some(c), .. } if *c == caps),
        "{decoded:?}"
    );
    let plain = codec::encode(&start(None)).unwrap();
    let value: ciborium::Value = ciborium::from_reader(plain.as_slice()).unwrap();
    let keys: Vec<String> = value
        .as_map()
        .unwrap()
        .iter()
        .filter_map(|(k, _)| k.as_text().map(str::to_owned))
        .collect();
    assert!(!keys.contains(&"capabilities".to_owned()), "{keys:?}");
}

/// One that sends a display has it read back.
#[test]
fn a_start_playback_s_display_round_trips() {
    let display = spoolframe_types::DisplayCapabilities {
        bit_depth: Some(10),
        hdr: Some([spoolframe_types::HdrFormat::Hdr10].into()),
        video_codecs: None,
        height: None,
        frame_rate: None,
    };
    let request = Request::StartPlayback {
        id: MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap(),
        selection: None,
        start_ms: None,
        bitmap: BitmapSubtitles::Auto,
        quality: Quality::Original,
        display: Some(display.clone()),
        capabilities: None,
        onward_share: None,
        source: None,
    };
    let decoded: Request = codec::decode(&codec::encode(&request).unwrap()).unwrap();
    assert!(
        matches!(&decoded, Request::StartPlayback { display: Some(d), .. } if *d == display),
        "{decoded:?}"
    );
}

#[test]
fn a_bitmap_mode_from_a_newer_client_is_unknown() {
    let mode: BitmapSubtitles = codec::decode(&codec::encode(&"draw_in_3d").unwrap()).unwrap();
    assert_eq!(mode, BitmapSubtitles::Unknown);
}

/// The item and started-playback replies as they were before P2-10, with
/// no `markers` (nor `chosen`): what an older server sent and an older
/// client reads.
mod before_markers {
    use crate::{PlaybackHandle, PlaybackPlan};
    use serde::{Deserialize, Serialize};
    use spoolframe_types::Item;

    #[derive(Debug, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum Reply {
        Item {
            // Boxed as the item grew; the same on the wire.
            item: Box<Item>,
            children: Vec<Item>,
        },
        PlaybackStarted {
            handle: PlaybackHandle,
            plan: PlaybackPlan,
            size: u64,
            epoch: u32,
        },
    }
}

fn playback_started(markers: Vec<Marker>) -> Reply {
    Reply::PlaybackStarted {
        handle: crate::PlaybackHandle::from("h"),
        plan: PlaybackPlan::Unsupported { reasons: vec![] },
        size: 12_345,
        chosen: None,
        epoch: 0,
        markers: markers.into(),
        duration: None,
        wan: None,
        seen_path: None,
    }
}

/// A started playback's running time keeps its wire name and unit,
/// `duration_ms` (its markers' are spoolframe-types').
#[test]
fn spans_and_times_keep_their_wire_form() {
    let mut started = playback_started(markers());
    if let Reply::PlaybackStarted { duration, .. } = &mut started {
        *duration = Some(Duration::from_millis(7_020_000));
    }
    let json = serde_json::to_value(&started).unwrap();
    assert_eq!(json["duration_ms"], 7_020_000);
    round_trip(Response::Ok(started));
}

/// An older server's replies were once read with no markers; since
/// PX-15 they are refused.
#[test]
fn an_older_server_s_replies_without_markers_do_not_decode() {
    let item = codec::encode(&before_markers::Reply::Item {
        item: Box::new(movie()),
        children: Vec::new(),
    })
    .unwrap();
    let started = codec::encode(&before_markers::Reply::PlaybackStarted {
        handle: crate::PlaybackHandle::from("h"),
        plan: PlaybackPlan::Unsupported { reasons: vec![] },
        size: 12_345,
        epoch: 0,
    })
    .unwrap();
    for bytes in [item, started] {
        let error = codec::decode::<Reply>(&bytes).unwrap_err();
        assert!(error.to_string().contains("missing field"), "{error}");
    }
}

/// A started playback's markers leave out a kind from a newer server, as
/// an item's do.
#[test]
fn a_started_playback_leaves_out_a_marker_kind_it_does_not_know() {
    let mut json = serde_json::to_value(playback_started(markers())).unwrap();
    json["markers"][1]["kind"] = "recap".into();
    let Reply::PlaybackStarted {
        markers: started, ..
    } = codec::decode(&codec::encode(&json).unwrap()).unwrap()
    else {
        panic!("not a started playback")
    };
    assert_eq!(*started, markers()[..1]);
}

#[test]
fn an_older_client_reads_an_item_that_has_markers() {
    let bytes = codec::encode(&Reply::Item {
        item: movie(),
        children: Vec::new(),
        markers: markers().into(),
        playlists: Vec::new(),
        liked: None,
        liked_children: Vec::new(),
        copies: None,
        show_type: None,
    })
    .unwrap();
    let before_markers::Reply::Item { item, children } = codec::decode(&bytes).unwrap() else {
        panic!("not an item")
    };
    assert_eq!((*item, children), (movie(), Vec::new()));
}

/// The started-playback reply as it was before its `duration_ms`.
mod before_duration {
    use crate::{ChosenTracks, PlaybackHandle, PlaybackPlan};
    use serde::{Deserialize, Serialize};
    use spoolframe_types::Marker;

    #[derive(Debug, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum Reply {
        PlaybackStarted {
            handle: PlaybackHandle,
            plan: PlaybackPlan,
            size: u64,
            chosen: Option<ChosenTracks>,
            epoch: u32,
            markers: Vec<Marker>,
        },
    }
}

#[test]
fn an_older_server_s_started_playback_has_no_running_time() {
    let bytes = codec::encode(&before_duration::Reply::PlaybackStarted {
        handle: crate::PlaybackHandle::from("h"),
        plan: PlaybackPlan::Unsupported { reasons: vec![] },
        size: 12_345,
        chosen: None,
        epoch: 0,
        markers: markers(),
    })
    .unwrap();
    let Reply::PlaybackStarted { duration, .. } = codec::decode(&bytes).unwrap() else {
        panic!("not a started playback")
    };
    assert_eq!(duration, None);
}

/// The replies that carry `wan`, as they were before it.
mod before_wan {
    use crate::{ChosenTracks, PlaybackHandle, PlaybackPlan};
    use serde::{Deserialize, Serialize};
    use spoolframe_types::Marker;

    #[derive(Debug, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum Reply {
        PlaybackStarted {
            handle: PlaybackHandle,
            plan: PlaybackPlan,
            size: u64,
            chosen: Option<ChosenTracks>,
            epoch: u32,
            markers: Vec<Marker>,
            duration_ms: Option<u64>,
        },
        PlaybackChanged {
            plan: PlaybackPlan,
            size: u64,
            epoch: u32,
        },
    }
}

#[test]
fn an_older_server_s_playback_replies_have_no_wan_verdict() {
    let plan = || PlaybackPlan::Unsupported { reasons: vec![] };
    let started = codec::encode(&before_wan::Reply::PlaybackStarted {
        handle: crate::PlaybackHandle::from("h"),
        plan: plan(),
        size: 1,
        chosen: None,
        epoch: 0,
        markers: markers(),
        duration_ms: None,
    })
    .unwrap();
    let Reply::PlaybackStarted { wan, .. } = codec::decode(&started).unwrap() else {
        panic!("not a started playback")
    };
    assert_eq!(wan, None);
    let changed = codec::encode(&before_wan::Reply::PlaybackChanged {
        plan: plan(),
        size: 1,
        epoch: 0,
    })
    .unwrap();
    let Reply::PlaybackChanged { wan, .. } = codec::decode(&changed).unwrap() else {
        panic!("not a changed playback")
    };
    assert_eq!(wan, None);
}

/// A verdict is sent either way, `false` too; no verdict is no field, and
/// an older client reads a reply that has one.
#[test]
fn the_wan_verdict_is_sent_only_when_there_is_one() {
    let with = |verdict| {
        let mut started = playback_started(markers());
        if let Reply::PlaybackStarted { wan, .. } = &mut started {
            *wan = verdict;
        }
        started
    };
    let json = |verdict| serde_json::to_value(with(verdict)).unwrap();
    assert_eq!(json(Some(true))["wan"], true);
    assert_eq!(json(Some(false))["wan"], false);
    assert!(json(None).get("wan").is_none());
    round_trip(Response::Ok(with(Some(true))));
    let bytes = codec::encode(&with(Some(true))).unwrap();
    assert!(codec::decode::<before_wan::Reply>(&bytes).is_ok());
}

/// An older server's replies have no seen path; one without a verdict
/// sends no field, and an older client reads a reply that has one.
#[test]
fn the_seen_path_is_optional_both_ways() {
    let plan = || PlaybackPlan::Unsupported { reasons: vec![] };
    let changed = codec::encode(&before_wan::Reply::PlaybackChanged {
        plan: plan(),
        size: 1,
        epoch: 0,
    })
    .unwrap();
    let Reply::PlaybackChanged { seen_path, .. } = codec::decode(&changed).unwrap() else {
        panic!("not a changed playback")
    };
    assert_eq!(seen_path, None);
    let lan = crate::SeenPath::new(
        crate::SeenPathKind::Lan,
        Some("192.168.86.7:54983".parse().unwrap()),
        None,
    );
    let with = |seen: Option<crate::SeenPath>| {
        let mut started = playback_started(markers());
        if let Reply::PlaybackStarted { seen_path, .. } = &mut started {
            *seen_path = seen;
        }
        started
    };
    let json = |seen| serde_json::to_value(with(seen)).unwrap();
    assert!(json(None).get("seen_path").is_none());
    assert_eq!(
        json(Some(lan.clone()))["seen_path"],
        serde_json::json!({"kind": "lan", "addr": "192.168.86.7:54983"})
    );
    let bytes = codec::encode(&with(Some(lan.clone()))).unwrap();
    let Reply::PlaybackStarted { seen_path, .. } = codec::decode(&bytes).unwrap() else {
        panic!("not a started playback")
    };
    assert_eq!(seen_path, Some(lan));
    assert!(codec::decode::<before_wan::Reply>(&bytes).is_ok());
}

/// A kind of path a later server names reads as `Unknown`.
#[test]
fn a_path_kind_not_known_reads_as_unknown() {
    let seen: crate::SeenPath =
        serde_json::from_value(serde_json::json!({"kind": "satellite"})).unwrap();
    assert_eq!(seen.kind, crate::SeenPathKind::Unknown);
    assert_eq!((seen.addr, seen.relay), (None, None));
}

/// A started playback whose path is of a kind a later server names reads
/// whole over CBOR, the kind as `Unknown`.
#[test]
fn a_started_playback_on_a_path_kind_not_known_reads_whole() {
    let mut started = playback_started(markers());
    let Reply::PlaybackStarted { seen_path, .. } = &mut started else {
        panic!("not a started playback")
    };
    *seen_path = Some(crate::SeenPath::new(
        crate::SeenPathKind::Lan,
        Some("192.168.86.7:54983".parse().unwrap()),
        None,
    ));
    let mut value: ciborium::Value =
        ciborium::from_reader(codec::encode(&started).unwrap().as_slice()).unwrap();
    let ciborium::Value::Map(fields) = &mut value else {
        panic!("not a map")
    };
    let (_, ciborium::Value::Map(path)) = fields
        .iter_mut()
        .find(|(key, _)| key.as_text() == Some("seen_path"))
        .unwrap()
    else {
        panic!("no seen path")
    };
    let (_, kind) = path
        .iter_mut()
        .find(|(key, _)| key.as_text() == Some("kind"))
        .unwrap();
    *kind = "satellite".into();
    let mut bytes = Vec::new();
    ciborium::into_writer(&value, &mut bytes).unwrap();
    let read: Reply = codec::decode(&bytes).unwrap();
    let Reply::PlaybackStarted { seen_path, .. } = &mut started else {
        unreachable!()
    };
    *seen_path = Some(crate::SeenPath::new(
        crate::SeenPathKind::Unknown,
        Some("192.168.86.7:54983".parse().unwrap()),
        None,
    ));
    assert_eq!(read, started);
}

#[test]
fn an_older_client_reads_a_started_playback_that_has_markers() {
    let bytes = codec::encode(&playback_started(markers())).unwrap();
    let before_markers::Reply::PlaybackStarted { handle, size, .. } =
        codec::decode(&bytes).unwrap()
    else {
        panic!("not a started playback")
    };
    assert_eq!((handle.as_str(), size), ("h", 12_345));
}

/// A reply is one frame: a whole chunk has to fit one, with its framing.
#[test]
fn a_whole_subtitle_chunk_fits_a_frame() {
    let reply = Response::Ok(Reply::SubtitleChunk {
        format: SubtitleFormat::WebVtt,
        bytes: vec![0xAB; crate::SUBTITLE_CHUNK as usize],
        total: u64::MAX,
        version: u64::MAX,
    });
    assert!(codec::encode(&reply).unwrap().len() < MAX_FRAME as usize);
}

/// A resume makes a session and a trust change can end them: neither may be
/// sent again on its own; listing the trusted profiles may (P4-01).
#[test]
fn trust_requests_are_retried_only_when_they_read() {
    use crate::policy::retry_safe;
    assert!(retry_safe(&Request::TrustedProfiles));
    assert!(!retry_safe(&Request::ResumeProfile {
        user_id: "local:x".into()
    }));
    assert!(!retry_safe(&Request::SetDeviceTrust {
        device: None,
        trusted: false,
        auto_login: false,
    }));
}

/// Deleting a device (P4-03) is the session user's, ends sessions, and so
/// is never sent twice on its own; the apps encode it by hand. Its device
/// is always named: there is no "this device" form, which is `Logout`.
#[test]
fn forgetting_a_device_needs_a_session_is_not_retried_and_names_the_device() {
    use crate::policy::retry_safe;
    let forget = Request::ForgetDevice {
        device: "ab".into(),
    };
    assert!(!forget.is_pre_auth());
    assert!(!retry_safe(&forget));
    assert_eq!(
        serde_json::to_value(&forget).unwrap(),
        serde_json::json!({"type": "forget_device", "device": "ab"})
    );
    let unnamed: Result<Request, _> =
        serde_json::from_value(serde_json::json!({"type": "forget_device"}));
    assert!(unnamed.is_err(), "{unnamed:?}");
}

/// What the apps encode by hand (P4-01): the tags and field names.
#[test]
fn trust_requests_have_their_wire_names() {
    let value = |request: Request| -> serde_json::Value { serde_json::to_value(request).unwrap() };
    assert_eq!(
        value(Request::TrustedProfiles),
        serde_json::json!({"type": "trusted_profiles"})
    );
    assert_eq!(
        value(Request::ResumeProfile {
            user_id: "local:u".into()
        }),
        serde_json::json!({"type": "resume_profile", "user_id": "local:u"})
    );
    assert_eq!(
        value(Request::SetDeviceTrust {
            device: None,
            trusted: true,
            auto_login: false
        }),
        serde_json::json!({
            "type": "set_device_trust", "device": null, "trusted": true, "auto_login": false
        })
    );
    assert_eq!(
        value(Request::BeginDeviceSignIn { remember: true }),
        serde_json::json!({"type": "begin_device_sign_in", "remember": true})
    );
}

/// "Remember" is never assumed (P4-01): a sign-in without it is refused,
/// not read as a sign-in that remembers or forgets.
#[test]
fn a_sign_in_must_say_whether_to_remember() {
    let without: Result<Request, _> = serde_json::from_value(serde_json::json!({
        "type": "login_password", "username": "alice", "password": "hunter2"
    }));
    assert!(without.is_err(), "{without:?}");
    let without: Result<Request, _> =
        serde_json::from_value(serde_json::json!({"type": "begin_device_sign_in"}));
    assert!(without.is_err(), "{without:?}");
}

/// The server's addresses come only as an event since revision 7: a
/// request for them is one this build does not know, and the server
/// answers it `Unsupported`.
#[test]
fn the_server_addresses_request_is_gone() {
    let request: Request =
        serde_json::from_value(serde_json::json!({"type": "server_addresses"})).unwrap();
    assert_eq!(request, Request::Unknown);
}

/// `value` in CBOR, then each of `fields` left out of its map in turn:
/// every one must be refused as missing, not filled in (PX-15).
fn assert_each_required<T: Serialize + DeserializeOwned + Debug>(value: &T, fields: &[&str]) {
    let full: ciborium::Value =
        ciborium::from_reader(codec::encode(value).unwrap().as_slice()).unwrap();
    for field in fields {
        let ciborium::Value::Map(mut entries) = full.clone() else {
            panic!("{value:?} is not a map");
        };
        let before = entries.len();
        entries.retain(|(key, _)| key.as_text() != Some(field));
        assert_eq!(
            entries.len(),
            before - 1,
            "{field} is not a key of {value:?}"
        );
        let error = codec::decode::<T>(&codec::encode(&ciborium::Value::Map(entries)).unwrap())
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("missing field `{field}`")),
            "{field}: {error}"
        );
    }
}

fn movie_id() -> MediaId {
    MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap()
}

/// What was `serde(default)` before PX-15 is required: the requests.
#[test]
fn a_request_missing_a_field_is_refused() {
    assert_each_required(
        &RequestEnvelope {
            session: None,
            request: Request::Ping,
        },
        &["session"],
    );
    assert_each_required(&hello(), &["device_name", "capabilities"]);
    assert_each_required(
        &Request::PlaybackPlan {
            id: movie_id(),
            selection: None,
            bitmap: BitmapSubtitles::Auto,
            display: None,
        },
        &["selection", "bitmap"],
    );
    assert_each_required(
        &Request::StartPlayback {
            id: movie_id(),
            selection: None,
            start_ms: None,
            bitmap: BitmapSubtitles::Auto,
            quality: Default::default(),
            display: None,
            capabilities: None,
            onward_share: None,
            source: None,
        },
        &["selection", "start_ms", "bitmap"],
    );
    assert_each_required(
        &Request::SetPinRequired {
            device: None,
            required: true,
        },
        &["device"],
    );
    assert_each_required(
        &Request::ChangeSubtitle {
            handle: crate::PlaybackHandle::from("h"),
            subtitle: None,
            bitmap: BitmapSubtitles::Auto,
            position_ms: 0,
            display: None,
            onward_share: None,
        },
        &["bitmap"],
    );
    assert_each_required(
        &Request::ChangeAudio {
            handle: crate::PlaybackHandle::from("h"),
            audio: 0,
            bitmap: BitmapSubtitles::Auto,
            position_ms: 0,
            display: None,
            onward_share: None,
        },
        &["audio", "bitmap", "position_ms"],
    );
    assert_each_required(
        &Selection {
            audio: None,
            subtitle: None,
        },
        &["audio", "subtitle"],
    );
}

/// And the replies.
#[test]
fn a_reply_missing_a_field_is_refused() {
    assert_each_required(
        &Reply::Item {
            item: movie(),
            children: Vec::new(),
            markers: spoolframe_types::Markers::default(),
            playlists: Vec::new(),
            liked: None,
            liked_children: Vec::new(),
            copies: None,
            show_type: None,
        },
        &["markers"],
    );
    assert_each_required(
        &Reply::PlaybackPlan {
            plan: PlaybackPlan::Unsupported { reasons: vec![] },
            chosen: None,
        },
        &["chosen"],
    );
    assert_each_required(
        &playback_started(Vec::new()),
        &["chosen", "epoch", "markers"],
    );
    assert_each_required(
        &UserSummary {
            user_id: "local:1".into(),
            username: "alice".into(),
            display_name: "Alice".into(),
            role: spoolframe_types::Role::Consumer,
            locked: false,
            pin: None,
            portable: Vec::new(),
        },
        &["locked", "portable"],
    );
    assert_each_required(
        &crate::DeviceInfo {
            endpoint_id: crate::EndpointKey::from_bytes([0xab; 32]),
            name: None,
            platform: None,
            last_seen_at: spoolframe_types::serde_time::unix_seconds::from_wire(0),
            pin_required: false,
            trusted: false,
            auto_login: false,
            this_device: false,
        },
        &["name"],
    );
    assert_each_required(
        &crate::DeviceSignInRequest {
            device_name: None,
            client_name: "spoolframe-tvos".into(),
            platform: spoolframe_types::Platform::Tvos,
            requested_at: spoolframe_types::serde_time::unix_seconds::from_wire(0),
            remember: false,
            requested_from: None,
        },
        &["device_name", "requested_from"],
    );
    assert_each_required(
        &crate::DeviceAddress {
            address: "127.0.0.1".into(),
            network: crate::AddressNetwork::Loopback,
        },
        &["address", "network"],
    );
}

/// And the media reads.
#[test]
fn a_media_read_or_its_reply_missing_a_field_is_refused() {
    assert_each_required(
        &crate::MediaRead {
            session: SessionId::from("s"),
            handle: crate::PlaybackHandle::from("h"),
            offset: 0,
            length: 1,
            epoch: 0,
            segment: None,
            variant: 0,
        },
        &["epoch", "segment"],
    );
    assert_each_required(
        &crate::MediaReadReply {
            sent: 1,
            size: 1,
            complete: true,
            epoch: 0,
        },
        &["complete", "epoch"],
    );
}

/// Where a device asked to sign in from (PX-09 finding 27): each network
/// by its wire name, and one a newer server names is `Unknown`.
#[test]
fn a_device_address_s_network_has_its_wire_name() {
    use crate::{AddressNetwork, DeviceAddress};
    for (network, name) in [
        (AddressNetwork::Loopback, "loopback"),
        (AddressNetwork::Local, "local"),
        (AddressNetwork::Internet, "internet"),
    ] {
        let address = DeviceAddress {
            address: "203.0.113.9".into(),
            network,
        };
        round_trip(address.clone());
        let value: ciborium::Value =
            ciborium::from_reader(codec::encode(&address).unwrap().as_slice()).unwrap();
        let ciborium::Value::Map(entries) = value else {
            panic!("not a map");
        };
        assert!(
            entries
                .iter()
                .any(|(key, value)| key.as_text() == Some("network")
                    && value.as_text() == Some(name)),
            "{network:?}"
        );
    }
    #[derive(Serialize)]
    struct Newer {
        address: &'static str,
        network: &'static str,
    }
    let bytes = codec::encode(&Newer {
        address: "203.0.113.9",
        network: "satellite",
    })
    .unwrap();
    assert_eq!(
        codec::decode::<DeviceAddress>(&bytes).unwrap().network,
        AddressNetwork::Unknown
    );
}

fn redeem() -> crate::RedeemInvite {
    crate::RedeemInvite {
        code: "QW7K2MFPXR4T".into(),
        username: "mum".into(),
        display_name: Some("Mum".into()),
        password: "correct horse".into(),
    }
}

/// Redeeming an invite (P6-01) is a sign-in a stranger makes: next to
/// `Hello` and `LoginPassword`, before any session.
#[test]
fn redeeming_an_invite_round_trips_and_is_pre_auth() {
    round_trip(RequestEnvelope {
        session: None,
        request: Request::RedeemInvite(redeem()),
    });
    assert!(Request::RedeemInvite(redeem()).is_pre_auth());
    let bytes = codec::encode(&RequestEnvelope {
        session: None,
        request: Request::RedeemInvite(redeem()),
    })
    .unwrap();
    assert_eq!(
        codec::request_type(&bytes).as_deref(),
        Some("redeem_invite")
    );
}

/// Every field of it is required, the display name too, sent as `null`
/// for none.
#[test]
fn a_redemption_missing_a_field_is_refused() {
    assert_each_required(
        &Request::RedeemInvite(crate::RedeemInvite {
            display_name: None,
            ..redeem()
        }),
        &["code", "username", "display_name", "password"],
    );
}

/// It makes an account and uses up the invite: never sent twice on its
/// own.
#[test]
fn a_redemption_is_not_retried() {
    assert!(!crate::policy::retry_safe(&Request::RedeemInvite(redeem())));
}

#[test]
fn a_redemption_keeps_its_code_and_password_out_of_debug_output() {
    let shown = format!("{:?}", Request::RedeemInvite(redeem()));
    assert!(!shown.contains("QW7K"), "{shown}");
    assert!(!shown.contains("correct horse"), "{shown}");
    assert!(shown.contains("mum"), "{shown}");
}

/// An account made with an invite and a passkey: both halves before any
/// session, of feature `spoolframe:october-2026`, never retried, the
/// code out of `Debug`.
#[test]
fn an_invite_redeemed_with_a_passkey_round_trips_and_hides_its_code() {
    let begin = Request::BeginInvitePasskey(crate::BeginInvitePasskey {
        code: "QW7K2MFPXR4T".into(),
        username: "pia".into(),
        display_name: None,
    });
    let finish = Request::RedeemInviteWithPasskey(crate::RedeemInviteWithPasskey {
        code: "QW7K2MFPXR4T".into(),
        finish: FinishPasskeyRegistration {
            credential_id: vec![1, 2],
            attestation_object: vec![3],
            client_data_json: b"{}".to_vec(),
            name: "Pia's iPhone".into(),
        },
        remember: true,
    });
    for (request, wire) in [
        (begin, "begin_invite_passkey"),
        (finish, "redeem_invite_with_passkey"),
    ] {
        round_trip(request.clone());
        assert!(request.is_pre_auth());
        assert_eq!(request.feature(), Some(crate::Feature::October2026));
        assert!(!crate::policy::retry_safe(&request));
        let bytes = codec::encode(&RequestEnvelope {
            session: None,
            request: request.clone(),
        })
        .unwrap();
        assert_eq!(codec::request_type(&bytes).as_deref(), Some(wire));
        let shown = format!("{request:?}");
        assert!(!shown.contains("QW7K"), "{shown}");
    }
}

fn look_up() -> crate::LookupInvite {
    crate::LookupInvite {
        code: "qw7k-2mfp-xr4t".into(),
    }
}

/// Looking an invite up is done before joining, by a device with no
/// session: pre-auth, as redeeming it is.
#[test]
fn looking_up_an_invite_round_trips_and_is_pre_auth() {
    let envelope = RequestEnvelope {
        session: None,
        request: Request::LookupInvite(look_up()),
    };
    round_trip(envelope.clone());
    assert!(Request::LookupInvite(look_up()).is_pre_auth());
    let bytes = codec::encode(&envelope).unwrap();
    assert_eq!(
        codec::request_type(&bytes).as_deref(),
        Some("lookup_invite")
    );
    assert_each_required(&Request::LookupInvite(look_up()), &["code"]);
}

/// A wrong code counts toward the guess limit, so a lookup is not sent
/// twice on its own.
#[test]
fn a_lookup_is_not_retried() {
    assert!(!crate::policy::retry_safe(
        &Request::LookupInvite(look_up())
    ));
}

#[test]
fn a_lookup_keeps_its_code_out_of_debug_output() {
    let shown = format!("{:?}", Request::LookupInvite(look_up()));
    assert!(!shown.to_ascii_uppercase().contains("QW7K"), "{shown}");
}

#[test]
fn every_lookup_outcome_round_trips() {
    use crate::InviteLookupOutcome as Outcome;
    use crate::invite_admin::InviteKind;
    for outcome in [
        Outcome::Valid {
            kind: InviteKind::CreateUser,
            role: spoolframe_types::Role::Admin,
            expires_at: 1_792_003_200,
            inviter: Some("Andrey".into()),
            fingerprint: None,
        },
        Outcome::Valid {
            kind: InviteKind::PortableAccount,
            role: spoolframe_types::Role::Consumer,
            expires_at: 1_792_003_200,
            inviter: None,
            fingerprint: None,
        },
        Outcome::Valid {
            kind: InviteKind::Federation,
            role: spoolframe_types::Role::Consumer,
            expires_at: 1_792_003_200,
            inviter: Some("Andrey".into()),
            fingerprint: Some("PGJA-BHZ1-F68M-DFSE".into()),
        },
        Outcome::Expired { at: 1_792_003_200 },
        Outcome::Used,
        Outcome::Revoked,
        Outcome::NoMatch,
    ] {
        round_trip(Response::Ok(Reply::InviteLookup { outcome }));
    }
}

/// P8-01: a server from before federation sends no fingerprint, and an
/// outcome without one is sent as it did.
#[test]
fn a_lookup_without_a_fingerprint_is_the_one_before_it() {
    use crate::InviteLookupOutcome as Outcome;
    let without = Outcome::Valid {
        kind: crate::invite_admin::InviteKind::CreateUser,
        role: spoolframe_types::Role::Consumer,
        expires_at: 1,
        inviter: None,
        fingerprint: None,
    };
    let json = serde_json::to_value(&without).unwrap();
    assert!(json.get("fingerprint").is_none(), "{json}");
    assert_eq!(serde_json::from_value::<Outcome>(json).unwrap(), without);
}

/// A newer server may tell a code apart in a way this build does not
/// know: the reply still reads, as `Unknown`.
#[test]
fn a_lookup_outcome_from_a_newer_server_reads_as_unknown() {
    #[derive(Serialize)]
    struct Newer {
        r#type: &'static str,
        outcome: Outcome,
    }
    #[derive(Serialize)]
    struct Outcome {
        r#type: &'static str,
        until: i64,
    }
    let bytes = codec::encode(&Newer {
        r#type: "invite_lookup",
        outcome: Outcome {
            r#type: "paused",
            until: 1,
        },
    })
    .unwrap();
    assert_eq!(
        codec::decode::<Reply>(&bytes).unwrap(),
        Reply::InviteLookup {
            outcome: crate::InviteLookupOutcome::Unknown
        }
    );
}

#[test]
fn the_invite_errors_round_trip() {
    for error in [
        Error::InviteInvalid,
        Error::InviteExpired,
        Error::InviteExhausted,
        Error::UsernameTaken,
    ] {
        round_trip(Response::Err(error));
    }
}

/// P7-04's root: seed 7, as the portable vectors.
fn tie_root() -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&[7; 32])
}

fn tie_user() -> crate::PortableUserId {
    crate::PortableUserId::from_bytes(tie_root().verifying_key().to_bytes()).unwrap()
}

fn tie_proofs() -> Vec<crate::TieProof> {
    use ed25519_dalek::Signer;
    let message = crate::tie_message(
        &crate::EndpointKey::from_bytes([0x5a; 32]),
        &[0xa5; 32],
        &tie_user(),
        "alice",
    )
    .unwrap();
    let device = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
    let credential = crate::UserDeviceCredential::new(
        tie_user(),
        crate::DevicePublicKey::from_bytes(device.verifying_key().to_bytes()).unwrap(),
        1,
        1_791_504_000,
        1_791_504_000 + 86_400,
        |m| tie_root().sign(m),
    );
    vec![
        crate::TieProof::Root {
            signature: tie_root().sign(&message).into(),
            root: None,
            genesis: None,
        },
        crate::TieProof::Device {
            credential,
            signature: device.sign(&message),
        },
    ]
}

/// P7-04's requests and replies go over the wire as they are, and each
/// needs a session.
#[test]
fn the_tie_messages_round_trip() {
    let mut requests = vec![Request::TieBegin, Request::Untie { user: tie_user() }];
    requests.extend(tie_proofs().into_iter().map(|proof| Request::TieFinish {
        user: tie_user(),
        proof,
    }));
    for request in requests {
        assert!(!request.is_pre_auth(), "{request:?}");
        round_trip(request);
    }
    round_trip(Response::Ok(Reply::TieChallenge {
        nonce: [0xa5; 32],
        server: crate::EndpointKey::from_bytes([0x5a; 32]),
        expires_in_secs: 300,
    }));
    for error in [Error::TieChallengeExpired, Error::PortableIdTaken] {
        round_trip(Response::Err(error));
    }
}

/// An account's ties (P7-09): two, one used and one never, as `WhoAmI`
/// lists them.
fn ties() -> Vec<crate::PortableTie> {
    vec![
        crate::PortableTie {
            id: tie_user(),
            tied_at: 1_791_504_000,
            last_used_at: Some(1_791_590_400),
        },
        crate::PortableTie {
            id: crate::PortableUserId::from_bytes([0x33; 32]).unwrap(),
            tied_at: 1_791_504_100,
            last_used_at: None,
        },
    ]
}

/// P7-09: `UserSummary.portable` lists the account's ties, each with its
/// identity, when it was tied and when it was last used, every field
/// required; `Untie` names the identity to sever.
#[test]
fn an_account_s_ties_are_a_list_of_whole_ties() {
    round_trip(Reply::WhoAmI(admin_who_am_i(true)));
    for tie in ties() {
        assert_each_required(&tie, &["id", "tied_at", "last_used_at"]);
    }
    assert_each_required(&Request::Untie { user: tie_user() }, &["user"]);
}

/// Its nonce and server id are CBOR byte strings, and every field is
/// required.
#[test]
fn a_tie_challenge_is_bytes_and_whole() {
    let challenge = Reply::TieChallenge {
        nonce: [0xa5; 32],
        server: crate::EndpointKey::from_bytes([0x5a; 32]),
        expires_in_secs: 300,
    };
    let value: ciborium::Value =
        ciborium::from_reader(codec::encode(&challenge).unwrap().as_slice()).unwrap();
    let ciborium::Value::Map(entries) = value else {
        panic!("not a map");
    };
    let nonce = entries
        .iter()
        .find(|(key, _)| key.as_text() == Some("nonce"))
        .map(|(_, value)| value.clone());
    assert_eq!(nonce, Some(ciborium::Value::Bytes(vec![0xa5; 32])));
    assert_each_required(&challenge, &["nonce", "server", "expires_in_secs"]);
    assert_each_required(
        &Request::TieFinish {
            user: tie_user(),
            proof: tie_proofs().remove(0),
        },
        &["user", "proof"],
    );
}

/// Neither is a read: a tie uses its nonce up, a sever changes the
/// account. A second challenge only replaces the first.
#[test]
fn a_tie_is_never_sent_twice_but_a_challenge_may_be() {
    use crate::policy::retry_safe;
    assert!(retry_safe(&Request::TieBegin));
    assert!(!retry_safe(&Request::Untie { user: tie_user() }));
    for proof in tie_proofs() {
        assert!(!retry_safe(&Request::TieFinish {
            user: tie_user(),
            proof
        }));
    }
}

fn p7_08_user() -> crate::PortableUserId {
    crate::PortableUserId::from_bytes([0x33; 32]).unwrap()
}

fn p7_08_offer() -> crate::pairing::PairingOffer {
    use ed25519_dalek::SigningKey;
    crate::pairing::PairingOffer {
        code: crate::pairing::RelayCode::parse("ABCDE-FGHJK").unwrap(),
        device_key: crate::DevicePublicKey::from_bytes(
            SigningKey::from_bytes(&[9; 32]).verifying_key().to_bytes(),
        )
        .unwrap(),
        name: "Living room".into(),
    }
}

fn p7_08_answer() -> crate::pairing::PairingAnswer {
    use ed25519_dalek::{Signer, SigningKey};
    let root = SigningKey::from_bytes(&[7; 32]);
    let user = crate::PortableUserId::from_bytes(root.verifying_key().to_bytes()).unwrap();
    crate::pairing::PairingAnswer {
        credential: Box::new(crate::UserDeviceCredential::new(
            user,
            p7_08_offer().device_key,
            1,
            1,
            2,
            |m| root.sign(m),
        )),
        state: None,
        servers: vec![],
    }
}

#[test]
fn a_relay_code_reads_as_a_person_types_it() {
    use crate::pairing::RelayCode;
    let code = RelayCode::parse("abcde fghjk").unwrap();
    assert_eq!(code.as_str(), "ABCDEFGHJK");
    assert_eq!(code.display(), "ABCDE-FGHJK");
    // I and L read as 1, O as 0.
    assert_eq!(
        RelayCode::parse("IL0O1-23456").unwrap().as_str(),
        "11001".to_owned() + "23456"
    );
    assert!(RelayCode::parse("ABCDE").is_none());
    assert!(RelayCode::parse("ABCDE-FGHJU").is_none());
    assert!(serde_json::from_str::<RelayCode>("\"UUUUUUUUUU\"").is_err());
    let random = RelayCode::from_random([255; 10]);
    assert_eq!(RelayCode::parse(random.as_str()), Some(random));
}

/// P7-08: a lookup by genesis handle is its 64 hex digits on the wire,
/// as the genesis writes its handle.
#[test]
fn an_identity_record_by_handle_is_its_hex() {
    let request = Request::IdentityRecordByHandle { handle: [0xab; 32] };
    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"type": "identity_record_by_handle", "handle": "ab".repeat(32)})
    );
    assert_eq!(serde_json::from_value::<Request>(json).unwrap(), request);
    assert!(
        serde_json::from_value::<Request>(
            serde_json::json!({"type": "identity_record_by_handle", "handle": "ab"})
        )
        .is_err()
    );
}

/// `LoggedIn` without `password_change_required`, as a server before the
/// reset to revision 1 could send it, is refused: nothing is assumed.
#[test]
fn a_logged_in_without_password_change_required_is_refused() {
    #[derive(Serialize)]
    struct LoggedIn {
        #[serde(rename = "type")]
        kind: &'static str,
        session: SessionId,
        remembered: bool,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "snake_case")]
    enum Response {
        Ok(LoggedIn),
    }
    let bytes = codec::encode(&Response::Ok(LoggedIn {
        kind: "logged_in",
        session: SessionId::from("s"),
        remembered: true,
    }))
    .unwrap();
    let error = codec::decode::<crate::Response>(&bytes).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("missing field `password_change_required`"),
        "{error}"
    );
}

/// `ChangePassword` round-trips, and its debug form shows no password.
#[test]
fn a_change_password_keeps_its_passwords_out_of_the_log() {
    let request = Request::ChangePassword(crate::ChangePassword {
        current_password: "ABCD-EFGH-JKMN-PQRS".into(),
        new_password: "correct horse battery".into(),
    });
    let bytes = codec::encode(&request).unwrap();
    assert_eq!(codec::decode::<Request>(&bytes).unwrap(), request);
    let shown = format!("{request:?}");
    assert!(
        !shown.contains("ABCD") && !shown.contains("horse"),
        "{shown}"
    );
}

/// PX-47: leaving goes over the wire as it is, needs a session, and is
/// never sent twice; `LastAdmin` is its refusal.
#[test]
fn leaving_a_server_round_trips_and_is_never_retried() {
    let request = Request::LeaveServer;
    assert!(!request.is_pre_auth());
    assert!(!crate::policy::retry_safe(&request));
    round_trip(request);
    round_trip(Response::Err(Error::LastAdmin));
}

fn admin_who_am_i(can_leave: bool) -> WhoAmIReply {
    WhoAmIReply {
        user: UserSummary {
            user_id: "local:0192f1c4-5b6e-7a3d-9c41-2e8f7b6a5d4c".into(),
            username: "root".into(),
            display_name: "Root".into(),
            role: spoolframe_types::Role::Admin,
            locked: false,
            pin: None,
            portable: ties(),
        },
        can_leave,
    }
}

/// Whether the user may leave rides in `WhoAmI`, beside the user's own
/// fields: an older client, which reads the answer as a `UserSummary`,
/// still reads it.
#[test]
fn who_am_i_carries_whether_the_user_can_leave() {
    for can_leave in [false, true] {
        round_trip(Reply::WhoAmI(admin_who_am_i(can_leave)));
    }
    let reply = admin_who_am_i(false);
    let older: UserSummary = codec::decode(&codec::encode(&reply).unwrap()).unwrap();
    assert_eq!(older, reply.user);
}

/// `WhoAmI` without `can_leave`, as a server before the reset to
/// revision 1 could send it, is refused: nothing is assumed.
#[test]
fn a_who_am_i_without_can_leave_is_refused() {
    let full: ciborium::Value = ciborium::from_reader(
        codec::encode(&Reply::WhoAmI(admin_who_am_i(false)))
            .unwrap()
            .as_slice(),
    )
    .unwrap();
    let ciborium::Value::Map(mut entries) = full else {
        panic!("a reply is a map");
    };
    entries.retain(|(key, _)| key.as_text() != Some("can_leave"));
    let older = codec::encode(&ciborium::Value::Map(entries)).unwrap();
    let error = codec::decode::<Reply>(&older).unwrap_err();
    assert!(
        error.to_string().contains("missing field `can_leave`"),
        "{error}"
    );
}

/// PX-49: the experimental features a Hello asks for, and those a
/// server's answer names.
mod experimental_features {
    use super::*;
    use crate::MAX_HELLO_TEXT;
    use crate::experimental::{self, HTTP_PLAYBACK, HttpPlaybackRefusal};
    use crate::features::Feature;

    /// `Hello` as a server before PX-49 reads it, and as such a client
    /// sends it.
    #[derive(Debug, PartialEq, Serialize, serde::Deserialize)]
    struct OlderHello {
        protocol_version: u32,
        client_name: String,
        client_version: String,
        platform: spoolframe_types::Platform,
        #[serde(deserialize_with = "spoolframe_types::required::option")]
        device_name: Option<String>,
        #[serde(deserialize_with = "spoolframe_types::required::option")]
        capabilities: Option<ClientCapabilities>,
    }

    fn older(hello: &Hello) -> OlderHello {
        OlderHello {
            protocol_version: hello.protocol_version,
            client_name: hello.client_name.clone(),
            client_version: hello.client_version.clone(),
            platform: hello.platform,
            device_name: hello.device_name.clone(),
            capabilities: hello.capabilities.clone(),
        }
    }

    fn asking(names: &[&str]) -> Hello {
        Hello {
            experimental: names.iter().map(|n| n.to_string()).collect(),
            ..hello()
        }
    }

    #[test]
    fn a_hello_round_trips_with_and_without_the_features_it_asks_for() {
        round_trip(Request::Hello(asking(&[])));
        round_trip(Request::Hello(asking(&[HTTP_PLAYBACK, "teleport"])));
    }

    #[test]
    fn a_hello_round_trips_its_language() {
        round_trip(Request::Hello(Hello {
            language: Some("en-US".into()),
            ..hello()
        }));
    }

    #[test]
    fn a_hello_s_language_is_cut_as_its_other_strings_are() {
        let long = Hello {
            language: Some("x".repeat(MAX_HELLO_TEXT + 1)),
            ..hello()
        };
        let kept = long.within_bounds().language.unwrap();
        assert_eq!(kept.chars().count(), MAX_HELLO_TEXT);
    }

    #[test]
    fn a_hello_asking_for_none_is_what_an_older_client_sends() {
        assert_eq!(
            codec::encode(&asking(&[])).unwrap(),
            codec::encode(&older(&hello())).unwrap()
        );
    }

    #[test]
    fn an_older_client_s_hello_asks_for_none() {
        let bytes = codec::encode(&older(&hello())).unwrap();
        let hello: Hello = codec::decode(&bytes).unwrap();
        assert!(hello.experimental.is_empty());
    }

    #[test]
    fn an_older_server_reads_a_hello_that_asks_for_features() {
        let asked = asking(&[HTTP_PLAYBACK]);
        let bytes = codec::encode(&asked).unwrap();
        assert_eq!(codec::decode::<OlderHello>(&bytes).unwrap(), older(&asked));
    }

    fn info(experimental: Vec<String>) -> ServerInfo {
        ServerInfo {
            name: "Home Media".into(),
            endpoint_id: "e9c1".repeat(16).parse().unwrap(),
            server_id: "mzxw6ytbojtg633c".parse().unwrap(),
            protocol_version: PROTOCOL_VERSION,
            server_version: "0.8.0".into(),
            auth_methods: vec![AuthMethod::Password],
            web_url: None,
            experimental,
            features: crate::Features::empty(),
            invite_only: true,
        }
    }

    #[test]
    fn a_server_s_answer_names_what_it_turned_on_and_an_older_one_names_none() {
        round_trip(Reply::ServerInfo(info(vec![HTTP_PLAYBACK.into()])));
        let mut value = ciborium::Value::serialized(&info(vec![HTTP_PLAYBACK.into()])).unwrap();
        let ciborium::Value::Map(fields) = &mut value else {
            panic!("{value:?}");
        };
        fields.retain(|(key, _)| key.as_text() != Some("experimental"));
        let older = codec::decode::<ServerInfo>(&codec::encode(&value).unwrap()).unwrap();
        assert!(older.experimental.is_empty());
        // And none named is no field: what an older server sends.
        let none: ciborium::Value =
            ciborium::from_reader(codec::encode(&info(Vec::new())).unwrap().as_slice()).unwrap();
        let ciborium::Value::Map(fields) = none else {
            panic!("{none:?}");
        };
        assert!(
            fields
                .iter()
                .all(|(k, _)| k.as_text() != Some("experimental"))
        );
    }

    /// Regular features go as their names; none is no field, as an older
    /// peer sends.
    #[test]
    fn regular_features_go_as_names_and_none_is_no_field() {
        let on: crate::Features = Feature::October2026.into();
        let listed = ServerInfo {
            features: on,
            ..info(Vec::new())
        };
        round_trip(Reply::ServerInfo(listed.clone()));
        let value = ciborium::Value::serialized(&listed).unwrap();
        let ciborium::Value::Map(fields) = value else {
            panic!("{value:?}");
        };
        assert!(fields.iter().any(|(k, v)| k.as_text() == Some("features")
            && *v == ciborium::Value::Array(vec!["spoolframe:october-2026".into()])));
        let none: ciborium::Value =
            ciborium::from_reader(codec::encode(&info(Vec::new())).unwrap().as_slice()).unwrap();
        let ciborium::Value::Map(fields) = none else {
            panic!("{none:?}");
        };
        assert!(fields.iter().all(|(k, _)| k.as_text() != Some("features")));
        let hello = Hello {
            features: on,
            ..hello()
        };
        round_trip(Request::Hello(hello));
    }

    #[test]
    fn a_server_turns_on_only_what_it_knows_has_on_and_was_asked() {
        let asked: Vec<String> = ["teleport", HTTP_PLAYBACK, HTTP_PLAYBACK]
            .map(String::from)
            .to_vec();
        assert_eq!(
            experimental::turned_on(&asked, &[HTTP_PLAYBACK]),
            vec![HTTP_PLAYBACK.to_owned()]
        );
        assert!(experimental::turned_on(&asked, &[]).is_empty());
        assert!(experimental::turned_on(&[], &[HTTP_PLAYBACK]).is_empty());
    }

    #[test]
    fn a_hello_keeps_a_bounded_list_of_bounded_names() {
        let long = "x".repeat(MAX_HELLO_TEXT + 5);
        let many: Vec<String> = (0..experimental::MAX_ASKED + 3)
            .map(|n| format!("{long}{n}"))
            .collect();
        let hello = Hello {
            experimental: many,
            ..hello()
        }
        .within_bounds();
        assert_eq!(hello.experimental.len(), experimental::MAX_ASKED);
        assert!(
            hello
                .experimental
                .iter()
                .all(|n| n.chars().count() == MAX_HELLO_TEXT)
        );
    }

    #[test]
    fn the_http_playback_request_and_its_answers_round_trip() {
        let handle = crate::PlaybackHandle::from("h");
        round_trip(RequestEnvelope {
            session: Some(SessionId::from("s")),
            request: Request::HttpPlaybackUrl {
                handle: handle.clone(),
            },
        });
        let bytes = codec::encode(&RequestEnvelope {
            session: None,
            request: Request::HttpPlaybackUrl { handle },
        })
        .unwrap();
        assert_eq!(
            codec::request_type(&bytes).as_deref(),
            Some("http_playback_url")
        );
        round_trip(Reply::HttpPlaybackUrl {
            url: "http://192.168.1.10:7422/abc/master.m3u8".into(),
        });
        for reason in [
            HttpPlaybackRefusal::Off,
            HttpPlaybackRefusal::RelayOnly,
            HttpPlaybackRefusal::NoSuchPlayback,
            HttpPlaybackRefusal::Unsupported,
            HttpPlaybackRefusal::NoAddress,
        ] {
            round_trip(Reply::HttpPlaybackRefused { reason });
        }
    }

    #[test]
    fn a_refusal_from_a_newer_server_is_unknown() {
        #[derive(Serialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum Newer {
            HttpPlaybackRefused { reason: &'static str },
        }
        let bytes = codec::encode(&Newer::HttpPlaybackRefused { reason: "on_fire" }).unwrap();
        assert_eq!(
            codec::decode::<Reply>(&bytes).unwrap(),
            Reply::HttpPlaybackRefused {
                reason: HttpPlaybackRefusal::Unknown
            }
        );
    }

    #[test]
    fn asking_for_a_url_needs_a_session_and_may_be_asked_again() {
        let request = Request::HttpPlaybackUrl {
            handle: crate::PlaybackHandle::from("h"),
        };
        assert!(!request.is_pre_auth());
        assert!(crate::policy::retry_safe(&request));
        assert_eq!(crate::policy::server_wait(&request), Duration::ZERO);
    }
}

/// PX-40's messages, and what an older peer makes of them.
mod playlists {
    use super::*;
    use crate::playlists::{
        ItemKind, Kinds, PinNote, PinNoteReason, PlaylistEdit, PlaylistEntry, PlaylistOwnerKind,
        PlaylistPage, PlaylistShare, PlaylistSummary, ShareCandidate, ShareCandidatePage, UserKind,
        Visibility,
    };

    const EPISODES: Kinds = Kinds {
        movies: false,
        episodes: true,
        tracks: false,
    };

    fn summary() -> PlaylistSummary {
        PlaylistSummary {
            id: "0192f1c4-5b6e-7a3d-9c41-2e8f7b6a5d4c".into(),
            name: "Heists".into(),
            kinds: EPISODES,
            owner_kind: PlaylistOwnerKind::Mine,
            visibility: Visibility::Shared {
                with: vec![PlaylistShare::new(
                    "local:0192f1c4-5b6e-7a3d-9c41-2e8f7b6a5d4d",
                    true,
                )],
            },
            can_edit: true,
            can_manage: true,
            revision: 7,
            pinned: Some(0),
            builtin: None,
            owner_name: None,
            artwork: None,
            custom_art: false,
        }
    }

    /// Playlist covers (PX-53): a summary's picture, and the two requests;
    /// the fields are sent when not given, `null` and false, and refused
    /// when left out.
    #[test]
    fn playlist_art_round_trips_and_is_sent_when_not_given() {
        let cover: spoolframe_types::ArtworkId = "image:playlist/0f3a".parse().unwrap();
        let with = PlaylistSummary {
            artwork: Some(cover.clone()),
            custom_art: true,
            ..summary()
        };
        let json = serde_json::to_value(&with).unwrap();
        assert_eq!(json["artwork"], "image:playlist/0f3a");
        assert_eq!(json["custom_art"], true);
        round_trip(Response::Ok(Reply::PlaylistInfo(with)));
        let json = serde_json::to_value(summary()).unwrap();
        assert!(json["artwork"].is_null(), "{json}");
        assert_eq!(json["custom_art"], false, "{json}");
        assert_each_required(
            &summary(),
            &["builtin", "owner_name", "artwork", "custom_art"],
        );
        let remove = Request::RemovePlaylistArt { id: "x".into() };
        round_trip(RequestEnvelope {
            session: Some(SessionId::from("s")),
            request: remove.clone(),
        });
        assert!(crate::policy::retry_safe(&remove));
        round_trip(crate::resource::ResourceRequest::SetPlaylistArt {
            session: SessionId::from("s"),
            id: "x".into(),
            length: 1234,
        });
        round_trip(crate::resource::ResourceResponse::Ready {
            length: 0,
            metadata: crate::resource::ResourceMetadata::PlaylistArt { artwork: cover },
        });
        for error in [
            Error::NotAllowed,
            Error::ImageTooLarge {
                max_bytes: crate::playlists::MAX_ART_BYTES,
                max_pixels: crate::playlists::MAX_ART_PIXELS,
            },
            Error::ImageUnreadable,
        ] {
            round_trip(Response::Err(error));
        }
    }

    #[test]
    fn every_playlist_message_round_trips() {
        let id = "0192f1c4-5b6e-7a3d-9c41-2e8f7b6a5d4c".to_owned();
        for request in [
            Request::ListPlaylists,
            Request::GetPlaylist {
                id: id.clone().into(),
                offset: 0,
                limit: 50,
            },
            Request::CreatePlaylist {
                name: "Heists".into(),
                kinds: EPISODES,
                visibility: Visibility::ServerWide,
            },
            Request::UpdatePlaylist {
                id: id.clone().into(),
                name: None,
                kinds: Some(EPISODES),
                visibility: Some(Visibility::Personal),
            },
            Request::EditPlaylist {
                id: id.clone().into(),
                revision: 7,
                edits: vec![
                    PlaylistEdit::Add {
                        id: movie().id().clone(),
                        before: Some(3),
                    },
                    PlaylistEdit::Remove { entry: 4 },
                    PlaylistEdit::Move {
                        entry: 5,
                        before: None,
                    },
                ],
            },
            Request::DeletePlaylist {
                id: id.clone().into(),
            },
            Request::PinPlaylist {
                id: id.clone().into(),
                position: 2,
            },
            Request::PlayPlaylist {
                id: id.clone().into(),
                from: Some(3),
                shuffle: false,
                repeat: crate::playlists::Repeat::One,
                skip_watched: true,
            },
            Request::NextInPlaylist {
                id: id.clone().into(),
                after: 3,
            },
            Request::ImportPlexPlaylists { dry_run: true },
            Request::UnpinPlaylist { id: id.into() },
            Request::DismissPinNotes,
            Request::Like {
                items: vec![movie().id().clone()],
            },
            Request::Unlike {
                items: vec![movie().id().clone()],
            },
        ] {
            assert!(!request.is_pre_auth(), "{request:?}");
            round_trip(RequestEnvelope {
                session: Some(SessionId::from("s")),
                request,
            });
        }
        for reply in [
            Reply::Playlists {
                playlists: vec![summary()],
                pin_notes: vec![PinNote {
                    playlist_id: "x".into(),
                    name: "Gone".into(),
                    reason: PinNoteReason::Deleted,
                }],
            },
            Reply::Playlist(PlaylistPage {
                playlist: summary(),
                entries: vec![PlaylistEntry {
                    entry: 3,
                    item: movie(),
                    unavailable: true,
                    liked: false,
                }],
                offset: 0,
                total: 18,
                playable: 17,
                place: Some(3),
                settings: crate::playlists::PlaySettings {
                    shuffle: true,
                    repeat: crate::playlists::Repeat::All,
                    skip_watched: true,
                },
            }),
            Reply::PlaylistItem(crate::playlists::PlaylistNext {
                entry: 3,
                item: movie(),
                markers: markers().into(),
                liked: true,
            }),
            Reply::PlaylistFinished,
            Reply::PlexImport(crate::playlists::PlexImport {
                made: vec![crate::playlists::PlexImported {
                    name: "Heists".into(),
                    playlist_id: None,
                    entries: 18,
                }],
                unmapped: vec![crate::playlists::PlexUnmapped {
                    playlist: "Heists".into(),
                    title: Some("A trailer".into()),
                    reason: "a clip is not something Spoolframe plays".into(),
                }],
                notes: vec!["Cabin skipped".into()],
            }),
            Reply::PlaylistInfo(summary()),
            Reply::PlaylistEdited {
                revision: 8,
                added: Some(vec![3, 4]),
            },
        ] {
            round_trip(Response::Ok(reply));
        }
        for error in [
            Error::PlaylistReadOnly,
            Error::KindNotAllowed {
                kind: ItemKind::Movie,
            },
            Error::PlaylistConflict { revision: 9 },
        ] {
            round_trip(Response::Err(error));
        }
        for event in [
            Event::PlaylistChanged {
                id: "x".into(),
                revision: 1,
            },
            Event::PlaylistGone { id: "x".into() },
            Event::PinsChanged,
        ] {
            round_trip(event);
        }
    }

    #[test]
    fn reads_are_retried_and_changes_are_not() {
        use crate::policy::retry_safe;
        assert!(retry_safe(&Request::ListPlaylists));
        assert!(retry_safe(&Request::GetPlaylist {
            id: "x".into(),
            offset: 0,
            limit: 1,
        }));
        assert!(!retry_safe(&Request::EditPlaylist {
            id: "x".into(),
            revision: 0,
            edits: Vec::new(),
        }));
        assert!(!retry_safe(&Request::PinPlaylist {
            id: "x".into(),
            position: 0,
        }));
        // Liking twice is liking once.
        assert!(retry_safe(&Request::Like { items: Vec::new() }));
        assert!(retry_safe(&Request::Unlike { items: Vec::new() }));
    }

    /// A playback state carries when it was last viewed, and `null` when
    /// it does not say.
    #[test]
    fn a_last_view_round_trips_and_is_null_when_unknown() {
        let mut seen = movie();
        if let spoolframe_types::Item::Movie(m) = &mut seen {
            m.playback.last_viewed_at = Some(
                spoolframe_types::serde_time::unix_seconds::from_wire(1_791_000_000),
            );
        }
        let json = serde_json::to_value(&seen).unwrap();
        assert_eq!(json["playback"]["last_viewed_at"], 1_791_000_000);
        round_trip(Response::Ok(Reply::Home(crate::HomeScreen {
            continue_watching: vec![seen],
            next_up: Vec::new(),
            recently_added: Vec::new(),
            unavailable: Vec::new(),
            servers: Vec::new(),
        })));
        let mut json = serde_json::to_value(movie()).unwrap();
        assert!(json["playback"]["last_viewed_at"].is_null(), "{json}");
        // Kept by an SDK before it, with a download: read as none.
        json["playback"]
            .as_object_mut()
            .unwrap()
            .remove("last_viewed_at");
        let read: spoolframe_types::Item = serde_json::from_value(json).unwrap();
        assert_eq!(read, movie());
    }

    /// PX-43: a built-in playlist says which it is, an album says how
    /// much of it is liked and which of its tracks, and an entry or the
    /// one playing has its heart.
    #[test]
    fn likes_and_builtins_round_trip() {
        let album: MediaId = "plex:album:31".parse().unwrap();
        let track: MediaId = "plex:track:32".parse().unwrap();
        let liked = PlaylistSummary {
            name: "Liked".into(),
            builtin: Some(crate::playlists::Builtin::Liked),
            ..summary()
        };
        round_trip(Response::Ok(Reply::PlaylistInfo(liked)));
        round_trip(Response::Ok(Reply::Playlists {
            playlists: vec![PlaylistSummary {
                builtin: Some(crate::playlists::Builtin::All),
                ..summary()
            }],
            pin_notes: Vec::new(),
        }));
        let item = Reply::Item {
            item: movie(),
            children: Vec::new(),
            markers: spoolframe_types::Markers::default(),
            playlists: Vec::new(),
            liked: Some(crate::playlists::Liked::Some),
            liked_children: vec![track.clone()],
            copies: None,
            show_type: None,
        };
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(json["liked"], "some");
        assert_eq!(json["liked_children"][0], "plex:track:32");
        round_trip(Response::Ok(item));
        round_trip(RequestEnvelope {
            session: Some(SessionId::from("s")),
            request: Request::Like {
                items: vec![album, track],
            },
        });
    }

    /// Whom a playlist can be shared with, a page at a time; and the
    /// names of who it is shared with and of its owner, `null` when not
    /// given.
    #[test]
    fn share_candidates_and_names_round_trip() {
        round_trip(RequestEnvelope {
            session: Some(SessionId::from("s")),
            request: Request::ListShareCandidates {
                id: "x".into(),
                query: "ali".into(),
                offset: 0,
                limit: 50,
            },
        });
        assert!(crate::policy::retry_safe(&Request::ListShareCandidates {
            id: "x".into(),
            query: String::new(),
            offset: 0,
            limit: 50,
        }));
        let page = Reply::ShareCandidates(ShareCandidatePage {
            candidates: vec![
                ShareCandidate {
                    user_id: "local:0192f1c4-5b6e-7a3d-9c41-2e8f7b6a5d4d".into(),
                    display_name: "Alice".into(),
                    username: Some("alice".into()),
                    kind: UserKind::Local,
                },
                ShareCandidate {
                    user_id: format!("portable:{}", "ab".repeat(32)).into(),
                    display_name: "Bob".into(),
                    username: None,
                    kind: UserKind::Portable,
                },
            ],
            offset: 0,
            total: 2,
        });
        let json = serde_json::to_value(&page).unwrap();
        assert_eq!(json["type"], "share_candidates");
        assert_eq!(json["candidates"][0]["kind"], "local");
        assert!(json["candidates"][1].get("username").is_none(), "{json}");
        round_trip(Response::Ok(page));
        let named = PlaylistSummary {
            visibility: Visibility::Shared {
                with: vec![PlaylistShare {
                    display_name: Some("Alice".into()),
                    kind: Some(UserKind::Local),
                    ..PlaylistShare::new("local:0192f1c4-5b6e-7a3d-9c41-2e8f7b6a5d4d", true)
                }],
            },
            owner_name: Some("Carol".into()),
            ..summary()
        };
        let json = serde_json::to_value(&named).unwrap();
        assert_eq!(json["owner_name"], "Carol");
        assert_eq!(json["visibility"]["with"][0]["display_name"], "Alice");
        assert_eq!(json["visibility"]["with"][0]["kind"], "local");
        round_trip(Response::Ok(Reply::PlaylistInfo(named)));
        let json = serde_json::to_value(summary()).unwrap();
        assert!(json["owner_name"].is_null(), "{json}");
        // An item's reference to a playlist names its owner too, and
        // says `null` when it has none.
        let held = crate::playlists::PlaylistRef {
            id: "x".into(),
            name: "Heists".into(),
            owner_kind: PlaylistOwnerKind::SharedWithMe,
            builtin: None,
            owner_name: Some("Carol".into()),
            artwork: None,
        };
        assert_eq!(serde_json::to_value(&held).unwrap()["owner_name"], "Carol");
        round_trip(held.clone());
        let unnamed = crate::playlists::PlaylistRef {
            owner_name: None,
            ..held
        };
        let json = serde_json::to_value(&unnamed).unwrap();
        assert!(json["owner_name"].is_null(), "{json}");
        round_trip(unnamed.clone());
        assert_each_required(&unnamed, &["builtin", "owner_name", "artwork"]);
        assert_each_required(
            &PlaylistShare::new("local:0192f1c4-5b6e-7a3d-9c41-2e8f7b6a5d4c", true),
            &["display_name", "kind"],
        );
    }

    /// An item's playlists and hearts are base protocol: always sent,
    /// empty or `null` when it has none, and refused when left out.
    #[test]
    fn an_item_s_playlists_and_hearts_are_always_sent() {
        let without = Reply::Item {
            item: movie(),
            children: Vec::new(),
            markers: spoolframe_types::Markers::default(),
            playlists: Vec::new(),
            liked: None,
            liked_children: Vec::new(),
            copies: None,
            show_type: None,
        };
        let json = serde_json::to_value(&without).unwrap();
        assert_eq!(json["playlists"], serde_json::json!([]), "{json}");
        assert!(json["liked"].is_null(), "{json}");
        assert_eq!(json["liked_children"], serde_json::json!([]), "{json}");
        let read: Reply = serde_json::from_value(json).unwrap();
        assert_eq!(read, without);
        assert_each_required(&without, &["playlists", "liked", "liked_children"]);
    }

    #[test]
    fn playlist_parts_from_a_newer_peer_decode_as_unknown() {
        let visibility: Visibility =
            serde_json::from_value(serde_json::json!({"type": "friends_of_friends"})).unwrap();
        assert_eq!(visibility, Visibility::Unknown);
        let kind: PlaylistOwnerKind = serde_json::from_value(serde_json::json!("family")).unwrap();
        assert_eq!(kind, PlaylistOwnerKind::Unknown);
    }
}

/// PX-52, `spoolframe:play-history`: Recently played asks for a page,
/// of some kinds or all, and an item's playback state carries its play
/// count and last play, each left out when there is none, so an older
/// peer reads what it did.
mod play_history {
    use super::*;
    use crate::playlists::Kinds;

    #[test]
    fn recently_played_round_trips_and_is_safe_to_retry() {
        let music = Request::RecentlyPlayed {
            kinds: Some(Kinds {
                tracks: true,
                ..Kinds::default()
            }),
            offset: 20,
            limit: 20,
        };
        let json = serde_json::to_value(&music).unwrap();
        assert_eq!(json["type"], "recently_played");
        assert_eq!(json["kinds"]["tracks"], true);
        round_trip(RequestEnvelope {
            session: Some(SessionId::from("s")),
            request: music.clone(),
        });
        round_trip(RequestEnvelope {
            session: Some(SessionId::from("s")),
            request: Request::RecentlyPlayed {
                kinds: None,
                offset: 0,
                limit: 50,
            },
        });
        assert!(crate::policy::retry_safe(&music));
    }

    #[test]
    fn a_play_count_round_trips_and_is_sent_when_none() {
        let mut played = movie();
        if let Item::Movie(m) = &mut played {
            m.playback.play_count = 2;
            m.playback.last_played_at = Some(
                spoolframe_types::serde_time::unix_seconds::from_wire(1_791_000_000),
            );
        }
        let json = serde_json::to_value(&played).unwrap();
        assert_eq!(json["playback"]["play_count"], 2);
        assert_eq!(json["playback"]["last_played_at"], 1_791_000_000);
        round_trip(Response::Ok(Reply::Items {
            items: vec![played],
            total: 1,
            unavailable: Vec::new(),
            unavailable_sources: Vec::new(),
        }));
        let mut json = serde_json::to_value(movie()).unwrap();
        assert_eq!(json["playback"]["play_count"], 0, "{json}");
        assert!(json["playback"]["last_played_at"].is_null(), "{json}");
        // Kept by an SDK before them, with a download: read as none.
        let playback = json["playback"].as_object_mut().unwrap();
        playback.remove("play_count");
        playback.remove("last_played_at");
        let read: Item = serde_json::from_value(json).unwrap();
        assert_eq!(read, movie());
    }
}

/// `spoolframe:subtitle-sync` (PX-03): the three requests, their reply and
/// the event round-trip in CBOR; each is retried safely and may probe.
#[test]
fn subtitle_timing_round_trips() {
    let id = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
    let timing = spoolframe_types::SubtitleTiming {
        sync: spoolframe_types::SubtitleSync::Uncertain { score: 12 },
        offset_ms: -1_500,
        offset_by: Some("Alice".into()),
        offset_at: Some(spoolframe_types::serde_time::unix_seconds::from_wire(
            1_760_000_000,
        )),
    };
    for request in [
        Request::SyncSubtitle {
            id: id.clone(),
            track: 2,
        },
        Request::UseOriginalSubtitleTiming {
            id: id.clone(),
            track: 2,
        },
        Request::SetSubtitleOffset {
            id: id.clone(),
            track: 2,
            offset_ms: -1_500,
        },
    ] {
        assert!(crate::policy::retry_safe(&request));
        assert_eq!(
            crate::policy::server_wait(&request),
            crate::policy::wait::PROBE
        );
        round_trip(RequestEnvelope {
            session: Some(SessionId::from("s")),
            request,
        });
    }
    round_trip(Response::Ok(Reply::SubtitleTiming(timing.clone())));
    round_trip(Event::SubtitleTimingChanged {
        id,
        track: 2,
        timing,
    });
}

/// `spoolframe:subtitle-search` (PX-02): the three requests, their replies
/// and the two errors round-trip in CBOR; each is retried safely, and the
/// two that ask the site wait for it.
#[test]
fn subtitle_search_round_trips() {
    use spoolframe_types::{
        QuotaOf, SubtitleDownloaded, SubtitleOrigin, SubtitleResult, SubtitleRole, SubtitleSearch,
        SubtitleSourceState, SubtitleSourceStatus, SubtitleTrack,
    };
    let id = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
    for (request, wait) in [
        (
            Request::SearchSubtitles {
                id: id.clone(),
                language: Some("pt-BR".into()),
            },
            crate::policy::wait::SUBTITLE_SITE,
        ),
        (
            Request::SearchSubtitles {
                id: id.clone(),
                language: None,
            },
            crate::policy::wait::SUBTITLE_SITE,
        ),
        (
            Request::DownloadSubtitle {
                id: id.clone(),
                result: "subdl:3172974-3188291".into(),
            },
            crate::policy::wait::SUBTITLE_SITE,
        ),
        (
            Request::RemoveSubtitleDownload {
                id: id.clone(),
                download: "d1".into(),
            },
            Duration::ZERO,
        ),
    ] {
        // A download goes with an operation id: a retry would count a
        // paired server's twice.
        let download = matches!(request, Request::DownloadSubtitle { .. });
        assert_eq!(
            crate::policy::retry_safe(&request),
            !download,
            "{request:?}"
        );
        assert_eq!(crate::policy::server_wait(&request), wait);
        round_trip(RequestEnvelope {
            session: Some(SessionId::from("s")),
            request,
        });
    }
    round_trip(Response::Ok(Reply::SubtitleResults(SubtitleSearch {
        languages: vec!["en".into()],
        results: vec![SubtitleResult {
            id: "opensubtitles:1234567".into(),
            source: "opensubtitles".into(),
            release: "Film.2019.1080p.BluRay".into(),
            language: "en".into(),
            format: Some("srt".into()),
            fps_milli: Some(23_976),
            downloads: 5_000,
            rating: Some(87),
            hearing_impaired: true,
            forced: true,
            origin: SubtitleOrigin::Ai,
            hash_match: true,
            rejected: false,
            downloaded: false,
        }],
        sources: vec![
            SubtitleSourceStatus {
                source: "opensubtitles".into(),
                state: SubtitleSourceState::Found { found: 1 },
            },
            SubtitleSourceStatus {
                source: "subdl".into(),
                state: SubtitleSourceState::QuotaExhausted { resets_at: None },
            },
            SubtitleSourceStatus {
                source: "subdl".into(),
                state: SubtitleSourceState::RateLimited {
                    retry_after_ms: 1_000,
                },
            },
            SubtitleSourceStatus {
                source: "subdl".into(),
                state: SubtitleSourceState::Failed {
                    message: "SubDL cannot be reached".into(),
                },
            },
        ],
    })));
    // A site's state this build does not know reads as Unknown.
    let later: SubtitleSourceStatus = serde_json::from_value(serde_json::json!({
        "source": "subdl",
        "state": "paused",
        "until": 5,
    }))
    .unwrap();
    assert_eq!(later.state, SubtitleSourceState::Unknown);
    let found = serde_json::to_value(SubtitleSourceStatus {
        source: "subdl".into(),
        state: SubtitleSourceState::Found { found: 12 },
    })
    .unwrap();
    assert_eq!(
        found,
        serde_json::json!({ "source": "subdl", "state": "found", "found": 12 })
    );
    round_trip(Response::Ok(Reply::SubtitleDownloaded(
        SubtitleDownloaded {
            track: 3,
            subtitle: SubtitleTrack {
                language: Some("eng".into()),
                title: Some("English (OpenSubtitles)".into()),
                forced: false,
                default: false,
                external: true,
                role: SubtitleRole::Full,
                timing: None,
                download: None,
            },
            account_remaining: Some(19),
            user_remaining: None,
        },
    )));
    round_trip(Response::Err(Error::QuotaExhausted {
        whose: QuotaOf::Account,
        resets_at: Some(1_760_000_000),
        site: Some("subdl".into()),
    }));
    round_trip(Response::Err(Error::QuotaExhausted {
        whose: QuotaOf::User,
        resets_at: None,
        site: None,
    }));
    round_trip(Response::Err(Error::NoSubtitleSource));
}

/// `spoolframe:playlist-upcoming`: what comes up in a playlist, and its
/// settings saved alone.
mod playlist_upcoming {
    use super::*;
    use crate::playlists::{PlaylistEntry, Repeat};

    #[test]
    fn upcoming_and_settings_round_trip_and_are_safe_to_retry() {
        let upcoming = Request::UpcomingInPlaylist {
            id: "p".into(),
            limit: 20,
        };
        let settings = Request::SetPlaylistSettings {
            id: "p".into(),
            shuffle: true,
            repeat: Repeat::All,
            skip_watched: false,
        };
        assert_eq!(
            serde_json::to_value(&upcoming).unwrap()["type"],
            "upcoming_in_playlist"
        );
        assert_eq!(
            serde_json::to_value(&settings).unwrap()["type"],
            "set_playlist_settings"
        );
        for request in [upcoming, settings] {
            assert!(crate::policy::retry_safe(&request), "{request:?}");
            round_trip(RequestEnvelope {
                session: Some(SessionId::from("s")),
                request,
            });
        }
        round_trip(Response::Ok(Reply::PlaylistUpcoming {
            entries: vec![PlaylistEntry {
                entry: 3,
                item: movie(),
                unavailable: false,
                liked: true,
            }],
        }));
    }
}

/// `spoolframe:downloads` (PX-38): the requests, replies, event and read
/// of downloads, and what an older peer makes of a newer one's.
mod downloads {
    use super::*;
    use crate::downloads::{
        DownloadEstimate, DownloadFailure, DownloadFile, DownloadInfo, DownloadOptionsInfo,
        DownloadReadiness, DownloadSource, DownloadState, DownloadTracks, FileTracks,
        LeftOutSubtitle, OriginalDownload,
    };
    use crate::resource::{ResourceMetadata, ResourceRequest, ResourceResponse};

    /// Download options without `estimates`, as a server before 0.14.2
    /// sent them, are refused: an empty list is sent as one.
    #[test]
    fn options_without_estimates_are_refused() {
        let old = serde_json::json!({
            "tracks": MediaTracks::default(),
            "preferred": {"type": "chosen", "audio": [0], "subtitles": []},
            "profiles": ["Mobile"],
            "original": {"type": "as_is"},
            "left_out": [],
        });
        let mut bytes = Vec::new();
        ciborium::into_writer(&old, &mut bytes).unwrap();
        let error = ciborium::from_reader::<DownloadOptionsInfo, _>(bytes.as_slice()).unwrap_err();
        assert!(
            error.to_string().contains("missing field `estimates`"),
            "{error}"
        );
    }

    /// A server before the cause was sent says only why in words: the
    /// failure still decodes, its cause `other`.
    #[test]
    fn a_failure_without_a_cause_decodes_as_other() {
        let old = serde_json::json!({"type": "failed", "reason": "the conversion failed"});
        let mut bytes = Vec::new();
        ciborium::into_writer(&old, &mut bytes).unwrap();
        let state: DownloadState = ciborium::from_reader(bytes.as_slice()).unwrap();
        assert_eq!(
            state,
            DownloadState::Failed {
                reason: "the conversion failed".into(),
                cause: DownloadFailure::Other,
            }
        );
    }

    /// A cause a newer peer names is `Unknown`, and its failure decodes.
    #[test]
    fn an_unknown_cause_is_unknown() {
        let newer = serde_json::json!({
            "type": "failed",
            "reason": "x",
            "cause": {"type": "quota", "left": 0},
        });
        let mut bytes = Vec::new();
        ciborium::into_writer(&newer, &mut bytes).unwrap();
        let state: DownloadState = ciborium::from_reader(bytes.as_slice()).unwrap();
        assert_eq!(
            state,
            DownloadState::Failed {
                reason: "x".into(),
                cause: DownloadFailure::Unknown,
            }
        );
    }

    /// The cause's wire names, which the apps match on.
    #[test]
    fn a_cause_has_its_wire_name() {
        assert_eq!(
            [
                DownloadFailure::NoSpace { needed_bytes: 5 },
                DownloadFailure::ServerStoppedConverting,
                DownloadFailure::SourceMissing,
                DownloadFailure::Network,
                DownloadFailure::Other,
            ]
            .map(|cause| serde_json::to_value(cause).unwrap()),
            [
                serde_json::json!({"type": "no_space", "needed_bytes": 5}),
                serde_json::json!({"type": "server_stopped_converting"}),
                serde_json::json!({"type": "source_missing"}),
                serde_json::json!({"type": "network"}),
                serde_json::json!({"type": "other"}),
            ]
        );
    }

    /// A readiness a newer server names is `Unknown`, not an error.
    #[test]
    fn an_unknown_readiness_is_unknown() {
        let mut bytes = Vec::new();
        ciborium::into_writer(&"copying_now", &mut bytes).unwrap();
        let readiness: DownloadReadiness = ciborium::from_reader(bytes.as_slice()).unwrap();
        assert_eq!(readiness, DownloadReadiness::Unknown);
    }

    fn id() -> MediaId {
        MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap()
    }

    fn requests() -> Vec<Request> {
        vec![
            Request::DownloadOptions {
                id: id(),
                device: None,
            },
            Request::PrepareDownload {
                id: id(),
                source: DownloadSource::Original,
                tracks: DownloadTracks::All,
                device: None,
            },
            Request::PrepareDownload {
                id: id(),
                source: DownloadSource::Profile {
                    name: "Mobile".into(),
                },
                tracks: DownloadTracks::Chosen {
                    audio: vec![0],
                    subtitles: vec![0, 1],
                },
                device: None,
            },
            Request::DownloadStatus {
                ids: vec!["ab".repeat(16).into()],
            },
            Request::CancelDownload {
                id: "ab".repeat(16).into(),
            },
        ]
    }

    #[test]
    fn the_requests_round_trip_and_are_safe_to_retry() {
        for request in requests() {
            assert!(crate::policy::retry_safe(&request), "{request:?}");
            round_trip(RequestEnvelope {
                session: Some(SessionId::from("s")),
                request,
            });
        }
    }

    #[test]
    fn the_requests_are_tagged_by_their_snake_case_names() {
        let tags: Vec<_> = requests()
            .iter()
            .map(|r| serde_json::to_value(r).unwrap()["type"].clone())
            .collect();
        assert_eq!(
            tags,
            [
                "download_options",
                "prepare_download",
                "prepare_download",
                "download_status",
                "cancel_download"
            ]
        );
    }

    #[test]
    fn a_source_and_tracks_are_tagged_by_type() {
        let prepare = Request::PrepareDownload {
            id: id(),
            source: DownloadSource::Profile {
                name: "Mobile".into(),
            },
            tracks: DownloadTracks::Chosen {
                audio: vec![1],
                subtitles: vec![],
            },
            device: None,
        };
        let json = serde_json::to_value(&prepare).unwrap();
        assert_eq!(
            (json["source"].clone(), json["tracks"].clone()),
            (
                serde_json::json!({"type": "profile", "name": "Mobile"}),
                serde_json::json!({"type": "chosen", "audio": [1], "subtitles": []})
            )
        );
    }

    fn ready() -> DownloadInfo {
        DownloadInfo {
            id: "ab".repeat(16).into(),
            state: DownloadState::Ready {
                size: 5_731_000_000,
                sha256: "cd".repeat(32),
            },
            file: Some(DownloadFile {
                container: Container::Mp4,
                tracks: FileTracks {
                    audio: vec![0],
                    subtitles: vec![0, 1],
                },
            }),
            expected_size: Some(5_700_000_000),
            no_longer_available: false,
        }
    }

    /// A server before the expected size was sent: the download still
    /// decodes, with none.
    #[test]
    fn a_download_without_an_expected_size_decodes_with_none() {
        let old = serde_json::json!({
            "id": "ab".repeat(16),
            "state": {"type": "waiting"},
            "file": null,
        });
        let mut bytes = Vec::new();
        ciborium::into_writer(&old, &mut bytes).unwrap();
        let info: DownloadInfo = ciborium::from_reader(bytes.as_slice()).unwrap();
        assert_eq!(info.expected_size, None);
    }

    /// A `DownloadStatus` answer from a server before the size was said
    /// in it decodes, with none; one that says it keeps it.
    #[test]
    fn a_status_reply_says_the_expected_size_or_decodes_without() {
        let download = |extra: serde_json::Value| {
            let mut d = serde_json::json!({
                "id": "ab".repeat(16),
                "state": {"type": "waiting"},
                "file": null,
            });
            d.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            d
        };
        let decode = |d: serde_json::Value| {
            let reply = serde_json::json!({"type": "downloads", "downloads": [d], "gone": []});
            let mut bytes = Vec::new();
            ciborium::into_writer(&reply, &mut bytes).unwrap();
            let Reply::Downloads { mut downloads, .. } =
                ciborium::from_reader(bytes.as_slice()).unwrap()
            else {
                panic!("not a status reply");
            };
            downloads.remove(0).expected_size
        };
        assert_eq!(decode(download(serde_json::json!({}))), None);
        assert_eq!(
            decode(download(serde_json::json!({"expected_size": 7}))),
            Some(7)
        );
    }

    #[test]
    fn the_replies_round_trip() {
        for reply in [
            Reply::DownloadOptions(DownloadOptionsInfo {
                tracks: MediaTracks::default(),
                preferred: DownloadTracks::Chosen {
                    audio: vec![0, 2],
                    subtitles: vec![1],
                },
                profiles: vec!["Mobile".into()],
                original: OriginalDownload::Convert {
                    video: false,
                    audio: vec![1],
                },
                left_out: vec![LeftOutSubtitle {
                    subtitle: 3,
                    reason: "picture subtitles are not carried in an MP4 file".into(),
                }],
                estimates: vec![
                    DownloadEstimate {
                        source: DownloadSource::Original,
                        size_bytes: Some(4_000_000_000),
                        readiness: DownloadReadiness::ConvertsFirst,
                    },
                    DownloadEstimate {
                        source: DownloadSource::Profile {
                            name: "Mobile".into(),
                        },
                        size_bytes: None,
                        readiness: DownloadReadiness::Ready,
                    },
                ],
            }),
            Reply::Download(ready()),
            Reply::Downloads {
                downloads: vec![
                    ready(),
                    DownloadInfo {
                        id: "ef".repeat(16).into(),
                        state: DownloadState::Converting {
                            done_percent: Some(42),
                            eta_secs: Some(90),
                        },
                        file: None,
                        expected_size: None,
                        no_longer_available: false,
                    },
                ],
                gone: vec!["01".repeat(16).into()],
            },
            Reply::Downloads {
                downloads: Vec::new(),
                gone: Vec::new(),
            },
        ] {
            round_trip(Response::Ok(reply));
        }
        round_trip(Response::Err(Error::DownloadNotReady));
    }

    #[test]
    fn every_state_round_trips_in_its_event() {
        for state in [
            DownloadState::Waiting,
            DownloadState::Converting {
                done_percent: None,
                eta_secs: None,
            },
            DownloadState::Writing {
                done_percent: Some(7),
            },
            DownloadState::Ready {
                size: 1,
                sha256: "00".repeat(32),
            },
            DownloadState::Failed {
                reason: "the conversion failed".into(),
                cause: DownloadFailure::ServerStoppedConverting,
            },
            DownloadState::Failed {
                reason: "the media file changed".into(),
                cause: DownloadFailure::SourceMissing,
            },
            DownloadState::Failed {
                reason: "no room".into(),
                cause: DownloadFailure::NoSpace {
                    needed_bytes: 3 << 30,
                },
            },
        ] {
            round_trip(Event::DownloadChanged {
                id: "ab".repeat(16).into(),
                state,
            });
        }
    }

    #[test]
    fn what_a_newer_peer_adds_decodes_as_unknown() {
        let state: DownloadState = serde_json::from_str(r#"{"type": "paused"}"#).unwrap();
        let source: DownloadSource = serde_json::from_str(r#"{"type": "remote"}"#).unwrap();
        let tracks: DownloadTracks = serde_json::from_str(r#"{"type": "some"}"#).unwrap();
        let original: OriginalDownload = serde_json::from_str(r#"{"type": "x"}"#).unwrap();
        assert_eq!(
            (state, source, tracks, original),
            (
                DownloadState::Unknown,
                DownloadSource::Unknown,
                DownloadTracks::Unknown,
                OriginalDownload::Unknown
            )
        );
    }

    #[test]
    fn an_offline_watch_sync_round_trips_and_is_safe_to_retry() {
        use crate::downloads::{OfflineWatch, OfflineWatchOutcome};
        let sync = Request::SyncOfflineWatch {
            device_now: 1_790_003_600,
            entries: vec![
                OfflineWatch {
                    id: id(),
                    position_ms: Some(600_000),
                    watched: None,
                    at: 1_790_000_000,
                },
                OfflineWatch {
                    id: id(),
                    position_ms: None,
                    watched: Some(true),
                    at: 1_790_000_100,
                },
            ],
        };
        assert!(crate::policy::retry_safe(&sync));
        assert_eq!(
            serde_json::to_value(&sync).unwrap()["type"],
            "sync_offline_watch"
        );
        round_trip(RequestEnvelope {
            session: Some(SessionId::from("s")),
            request: sync,
        });
        round_trip(Response::Ok(Reply::OfflineWatchSynced {
            outcomes: vec![
                OfflineWatchOutcome::Applied,
                OfflineWatchOutcome::Older,
                OfflineWatchOutcome::NotTracked,
            ],
        }));
        assert_eq!(
            serde_json::from_str::<OfflineWatchOutcome>(r#""merged""#).unwrap(),
            OfflineWatchOutcome::Unknown
        );
    }

    #[test]
    fn a_read_of_a_download_round_trips() {
        round_trip(ResourceRequest::Download {
            session: SessionId::from("s"),
            id: "ab".repeat(16).into(),
            offset: 8 << 20,
            length: 8 << 20,
        });
        round_trip(ResourceResponse::Ready {
            length: 8 << 20,
            metadata: ResourceMetadata::Download {
                size: 5_731_000_000,
            },
        });
        assert_eq!(
            serde_json::to_value(ResourceMetadata::Download { size: 3 }).unwrap(),
            serde_json::json!({"type": "download", "size": 3})
        );
    }
}

mod music_downloads {
    use super::*;
    use crate::downloads::{
        DownloadSource, DownloadTracks, Followed, FollowedChange, FollowedTracks, OfflineLike,
        OfflinePlay, OfflineWatchOutcome,
    };

    fn track(key: &str) -> MediaId {
        MediaId::new(Namespace::Plex, MediaKind::Track, key).unwrap()
    }

    fn artist() -> MediaId {
        MediaId::new(Namespace::Plex, MediaKind::Artist, "30").unwrap()
    }

    #[test]
    fn a_track_s_aac_256_source_is_tagged_by_type() {
        let prepare = Request::PrepareDownload {
            id: track("32"),
            source: DownloadSource::Aac256,
            tracks: DownloadTracks::All,
            device: None,
        };
        assert_eq!(
            serde_json::to_value(&prepare).unwrap()["source"],
            serde_json::json!({"type": "aac256"})
        );
        round_trip(prepare);
    }

    #[test]
    fn a_changes_query_round_trips_and_is_safe_to_retry() {
        let changes = Request::MusicDownloadChanges {
            artists: vec![artist()],
            playlists: vec!["0192".into()],
            liked: true,
            since: Some("cursor".into()),
        };
        assert!(crate::policy::retry_safe(&changes));
        assert_eq!(
            serde_json::to_value(&changes).unwrap()["type"],
            "music_download_changes"
        );
        round_trip(RequestEnvelope {
            session: Some(SessionId::from("s")),
            request: changes,
        });
    }

    #[test]
    fn a_changes_query_names_its_cursor_even_when_there_is_none() {
        let without: Result<Request, _> = serde_json::from_value(serde_json::json!({
            "type": "music_download_changes",
            "artists": [],
            "playlists": [],
            "liked": true,
        }));
        assert!(without.is_err());
    }

    #[test]
    fn each_followed_thing_s_change_round_trips() {
        let reply = Reply::MusicDownloadChanges {
            changes: vec![
                FollowedChange {
                    followed: Followed::Artist { id: artist() },
                    tracks: FollowedTracks::Tracks {
                        tracks: vec![track("32"), track("33")],
                    },
                },
                FollowedChange {
                    followed: Followed::Playlist { id: "0192".into() },
                    tracks: FollowedTracks::Gone,
                },
                FollowedChange {
                    followed: Followed::Liked,
                    tracks: FollowedTracks::Unchanged,
                },
            ],
            cursor: "next".into(),
        };
        let json = serde_json::to_value(&reply).unwrap();
        assert_eq!(
            (
                json["changes"][0]["followed"].clone(),
                json["changes"][2].clone()
            ),
            (
                serde_json::json!({"type": "artist", "id": artist()}),
                serde_json::json!({"followed": {"type": "liked"}, "tracks": {"type": "unchanged"}})
            )
        );
        round_trip(Response::Ok(reply));
    }

    #[test]
    fn what_a_newer_peer_follows_decodes_as_unknown() {
        let followed: Followed = serde_json::from_str(r#"{"type": "genre"}"#).unwrap();
        let tracks: FollowedTracks = serde_json::from_str(r#"{"type": "diff"}"#).unwrap();
        assert_eq!(
            (followed, tracks),
            (Followed::Unknown, FollowedTracks::Unknown)
        );
    }

    #[test]
    fn an_offline_plays_sync_round_trips_and_is_safe_to_retry() {
        let sync = Request::SyncOfflinePlays {
            device_now: 1_790_003_600,
            plays: vec![OfflinePlay {
                track: track("32"),
                at: 1_790_000_000,
                played_ms: 240_000,
                source: Some(crate::recently_played::PlaySource::Queued),
            }],
            liked: vec![OfflineLike {
                track: track("33"),
                liked: false,
                at: 1_790_000_100,
            }],
        };
        assert!(crate::policy::retry_safe(&sync));
        assert_eq!(
            serde_json::to_value(&sync).unwrap()["type"],
            "sync_offline_plays"
        );
        round_trip(sync);
        round_trip(Response::Ok(Reply::OfflinePlaysSynced {
            plays: vec![OfflineWatchOutcome::Applied],
            liked: vec![OfflineWatchOutcome::Older],
        }));
    }
}

/// P8-04: a paired server's share of its uplink, on a re-plan it passes
/// on, is not on the wire when it has none, and a re-plan with none reads
/// as one with no share.
#[test]
fn a_re_plan_with_no_onward_share_has_none_on_the_wire() {
    let change = Request::ChangeQuality {
        handle: crate::PlaybackHandle::from("h"),
        quality: Quality::default(),
        bitmap: BitmapSubtitles::default(),
        position_ms: 0,
        display: None,
        onward_share: None,
    };
    let bytes = codec::encode(&change).unwrap();
    let value: ciborium::Value = ciborium::from_reader(bytes.as_slice()).unwrap();
    let ciborium::Value::Map(fields) = value else {
        panic!("{value:?}");
    };
    assert!(
        !fields
            .iter()
            .any(|(k, _)| k.as_text() == Some("onward_share")),
        "{fields:?}"
    );
    assert_eq!(codec::decode::<Request>(&bytes).unwrap(), change);
    round_trip(Request::ChangeQuality {
        handle: crate::PlaybackHandle::from("h"),
        quality: Quality::default(),
        bitmap: BitmapSubtitles::default(),
        position_ms: 0,
        display: None,
        onward_share: Some(100_000),
    });
}

/// P8-04: a paired server's item's playback that ended there goes to the
/// client with what its next use is told; an older peer reads it as an
/// event it does not know.
#[test]
fn a_playback_ended_event_goes_both_ways() {
    round_trip(Event::PlaybackEnded {
        handle: crate::PlaybackHandle::from("h"),
        error: Error::PlaybackStopped,
    });
}

/// A library sorted and filtered: `Items` takes a sort and a filter, each
/// left out when not asked, so a request without them is the one a plain
/// listing always was.
mod item_sort_filter {
    use super::*;
    use spoolframe_types::{
        Counted, DynamicRange, FilterPart, ItemFilter, ItemFilterValues, ItemSort, Resolution,
        SortKey, WatchedState,
    };

    fn library() -> LibraryId {
        LibraryId::new(Namespace::Plex, "1").unwrap()
    }

    #[test]
    fn items_without_a_sort_or_filter_is_the_request_an_older_peer_knew() {
        let plain = Request::Items {
            library: library(),
            offset: 0,
            limit: 50,
            sort: None,
            filter: None,
        };
        let json = serde_json::to_value(&plain).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"type": "items", "library": "plex:1", "offset": 0, "limit": 50})
        );
        let old: Request = serde_json::from_value(serde_json::json!({
            "type": "items", "library": "plex:1", "offset": 0, "limit": 50,
        }))
        .unwrap();
        assert_eq!(old, plain);
    }

    #[test]
    fn items_with_a_sort_and_filter_round_trips_and_is_safe_to_retry() {
        let sorted = Request::Items {
            library: library(),
            offset: 100,
            limit: 50,
            sort: Some(ItemSort {
                key: SortKey::Added,
                descending: true,
            }),
            filter: Some(ItemFilter {
                watched: vec![WatchedState::Unwatched, WatchedState::InProgress],
                genres: vec!["Drama".into()],
                year_from: Some(1990),
                year_to: Some(1999),
                resolutions: vec![Resolution::Uhd],
                dynamic_ranges: vec![DynamicRange::Hdr],
                content_ratings: vec!["PG-13".into()],
                sources: vec!["plex:2".parse().unwrap()],
                scope: Some(spoolframe_types::MetaScope::All),
            }),
        };
        let json = serde_json::to_value(&sorted).unwrap();
        assert_eq!(json["filter"]["sources"], serde_json::json!(["plex:2"]));
        assert_eq!(
            json["sort"],
            serde_json::json!({"key": "added", "descending": true})
        );
        assert_eq!(
            json["filter"]["watched"],
            serde_json::json!(["unwatched", "in_progress"])
        );
        assert_eq!(json["filter"]["resolutions"], serde_json::json!(["4k"]));
        round_trip(RequestEnvelope {
            session: Some(SessionId::from("s")),
            request: sorted.clone(),
        });
        assert!(crate::policy::retry_safe(&sorted));
    }

    #[test]
    fn filter_values_round_trip_and_are_safe_to_retry() {
        let ask = Request::ItemFilterValues {
            library: library(),
            scope: None,
        };
        assert_eq!(
            serde_json::to_value(&ask).unwrap(),
            serde_json::json!({"type": "item_filter_values", "library": "plex:1"})
        );
        round_trip(RequestEnvelope {
            session: Some(SessionId::from("s")),
            request: ask.clone(),
        });
        assert!(crate::policy::retry_safe(&ask));
        let values = ItemFilterValues {
            genres: vec![Counted {
                value: "Drama".into(),
                count: Some(12),
            }],
            years: vec![Counted {
                value: 1999,
                count: None,
            }],
            content_ratings: Vec::new(),
            resolutions: vec![Counted {
                value: Resolution::FullHd,
                count: Some(3),
            }],
            dynamic_ranges: vec![Counted {
                value: DynamicRange::Sdr,
                count: Some(3),
            }],
            sorts: vec![SortKey::Title, SortKey::LastPlayed],
            filters: vec![FilterPart::Watched, FilterPart::Genres],
            sources: Vec::new(),
        };
        let reply = Reply::ItemFilterValues {
            values: values.clone(),
        };
        let json = serde_json::to_value(&reply).unwrap();
        assert_eq!(
            json["values"]["years"],
            serde_json::json!([{"value": 1999}])
        );
        assert_eq!(
            json["values"]["sorts"],
            serde_json::json!(["title", "last_played"])
        );
        round_trip(Response::Ok(reply));
    }

    /// What a newer server lists that this build does not know reads as
    /// unknown, not as a failure to read the reply.
    #[test]
    fn filter_values_from_a_newer_server_read_as_unknown() {
        let read: Reply = serde_json::from_value(serde_json::json!({
            "type": "item_filter_values",
            "values": {
                "sorts": ["title", "loudness"],
                "filters": ["genres", "mood"],
                "resolutions": [{"value": "8k", "count": 1}],
            },
        }))
        .unwrap();
        let Reply::ItemFilterValues { values } = read else {
            panic!("not filter values");
        };
        assert_eq!(values.sorts, vec![SortKey::Title, SortKey::Unknown]);
        assert_eq!(
            values.filters,
            vec![FilterPart::Genres, FilterPart::Unknown]
        );
        assert_eq!(values.resolutions[0].value, Resolution::Unknown);
    }

    fn user(user_id: String) -> UserSummary {
        UserSummary {
            user_id: user_id.into(),
            username: "bob".into(),
            display_name: "Bob".into(),
            role: spoolframe_types::Role::Consumer,
            locked: false,
            pin: None,
            portable: Vec::new(),
        }
    }

    #[test]
    fn a_guest_is_a_portable_identitys_session() {
        let guest = user(format!("portable:{}", "ab".repeat(32)));
        assert!(guest.is_guest());
        assert_eq!(
            guest.portable_id().map(|id| id.to_string()),
            Some("ab".repeat(32))
        );
    }

    #[test]
    fn an_account_of_the_servers_own_is_no_guest() {
        let own = user("local:0192f1c4-5b6e-7a3d-9c41-2e8f7b6a5d4c".into());
        assert!(!own.is_guest());
        // Not 64 hex digits: no identity.
        assert!(!user("portable:xyz".into()).is_guest());
    }
}

/// The next episode's names are promised to the web UI: they never
/// change. Both requests are of feature `spoolframe:october-2026`,
/// read-only, and answered by `next_episode`, `null` at a show's end.
#[test]
fn the_next_episode_s_wire_names_are_fixed() {
    let episode = MediaId::new(Namespace::Plex, MediaKind::Episode, "7").unwrap();
    let show = MediaId::new(Namespace::Plex, MediaKind::Show, "3").unwrap();
    let next = Request::NextEpisode {
        item: episode,
        mode: crate::NextMode::FirstUnwatched,
        specials: true,
    };
    assert_eq!(
        serde_json::to_value(&next).unwrap(),
        serde_json::json!({
            "type": "next_episode",
            "item": "plex:episode:7",
            "mode": "first_unwatched",
            "specials": true,
        })
    );
    let in_order: Request = serde_json::from_value(serde_json::json!({
        "type": "next_episode", "item": "plex:episode:7", "mode": "in_order", "specials": false,
    }))
    .unwrap();
    assert!(matches!(
        in_order,
        Request::NextEpisode {
            mode: crate::NextMode::InOrder,
            specials: false,
            ..
        }
    ));
    let show_next = Request::ShowNext { show };
    assert_eq!(
        serde_json::to_value(&show_next).unwrap(),
        serde_json::json!({"type": "show_next", "show": "plex:show:3"})
    );
    for request in [next, show_next] {
        round_trip(request.clone());
        assert_eq!(request.feature(), Some(crate::Feature::October2026));
        assert!(crate::policy::retry_safe(&request));
    }
    let none = Reply::NextEpisode { item: None };
    assert_eq!(
        serde_json::to_value(&none).unwrap(),
        serde_json::json!({"type": "next_episode", "item": null})
    );
    round_trip(none);
    round_trip(Reply::NextEpisode {
        item: Some(movie()),
    });
}

/// A show's episode order (`spoolframe:meta-libraries`): asked and set by
/// the show, safe to send again, answered with the order.
#[test]
fn episode_order_requests_belong_to_meta_libraries() {
    let show: MediaId = "plex:show:3".parse().unwrap();
    let set = Request::SetEpisodeOrder {
        show: show.clone(),
        order: spoolframe_types::EpisodeOrder::Absolute,
    };
    assert_eq!(
        serde_json::to_value(&set).unwrap(),
        serde_json::json!({"type": "set_episode_order", "show": "plex:show:3", "order": "absolute"})
    );
    for request in [
        Request::EpisodeOrder { show: show.clone() },
        Request::ShowEpisodes { show },
        set,
    ] {
        round_trip(request.clone());
        assert_eq!(request.feature(), Some(crate::Feature::MetaLibraries));
        assert!(crate::policy::retry_safe(&request));
    }
    round_trip(Reply::EpisodeOrder {
        order: spoolframe_types::EpisodeOrder::Seasons,
    });
    round_trip(Reply::ShowEpisodes(spoolframe_types::ShowEpisodes {
        episodes: vec![movie()],
        absolute: vec![spoolframe_types::AbsoluteNumber {
            episode: movie().id().clone(),
            number: 26,
        }],
        numbered_by: spoolframe_types::Numbering::Plex,
        order: spoolframe_types::EpisodeOrder::Absolute,
    }));
}

/// `PlaylistEdited.added` from a server older than the field is absent,
/// which reads as `None`, not as no entries added.
#[test]
fn an_edit_s_added_entries_are_none_from_an_older_server() {
    let older: Reply = serde_json::from_value(serde_json::json!({
        "type": "playlist_edited", "revision": 4,
    }))
    .unwrap();
    assert_eq!(
        older,
        Reply::PlaylistEdited {
            revision: 4,
            added: None
        }
    );
    let none_added = Reply::PlaylistEdited {
        revision: 5,
        added: Some(Vec::new()),
    };
    assert_eq!(
        serde_json::to_value(&none_added).unwrap(),
        serde_json::json!({"type": "playlist_edited", "revision": 5, "added": []})
    );
}

/// A trusted profile from a server older than `pin_digits` reads as
/// `None`: the length is not known.
#[test]
fn a_trusted_profile_s_pin_digits_are_none_from_an_older_server() {
    let older: crate::TrustedProfile = serde_json::from_value(serde_json::json!({
        "user_id": "local:1", "username": "alice", "display_name": "Alice",
        "pin_required": true, "auto_login": false,
    }))
    .unwrap();
    assert_eq!(older.pin_digits, None);
}

/// `WatchChanged` names the items, a peer that does not know it reads
/// it as `Unknown`.
#[test]
fn watch_changed_has_its_wire_name() {
    let film = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
    let event = Event::WatchChanged { items: vec![film] };
    assert_eq!(
        serde_json::to_value(&event).unwrap(),
        serde_json::json!({"type": "watch_changed", "items": ["plex:movie:1"]})
    );
    round_trip(event);
}

/// `ContentChanged` names libraries and items, and leaves `every_item`
/// out when false; one from a newer server without it reads as false.
#[test]
fn content_changed_has_its_wire_name() {
    let film = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
    let library = LibraryId::new(Namespace::Plex, "2").unwrap();
    let event = Event::ContentChanged {
        libraries: vec![library],
        items: vec![film],
        every_item: false,
    };
    assert_eq!(
        serde_json::to_value(&event).unwrap(),
        serde_json::json!({
            "type": "content_changed", "libraries": ["plex:2"], "items": ["plex:movie:1"],
        })
    );
    round_trip(event);
    round_trip(Event::ContentChanged {
        libraries: Vec::new(),
        items: Vec::new(),
        every_item: true,
    });
}

/// `FlushCatalog` is `spoolframe:catalog-changes`'s, is not sent again on
/// a new connection, and a meta library in it is a meta library named.
#[test]
fn flush_catalog_is_gated_and_not_retried() {
    let flush = |target| Request::FlushCatalog { target };
    let everything = flush(crate::FlushTarget::Everything);
    assert_eq!(everything.feature(), Some(crate::Feature::CatalogChanges));
    assert!(!crate::policy::retry_safe(&everything));
    assert_eq!(
        serde_json::to_value(&everything).unwrap(),
        serde_json::json!({"type": "flush_catalog", "target": {"type": "everything"}})
    );
    round_trip(everything);
    let meta = flush(crate::FlushTarget::Library {
        id: LibraryId::meta(spoolframe_types::LibraryKind::Movies),
    });
    assert!(crate::meta_libraries::names_meta(&meta));
    let plex = flush(crate::FlushTarget::Library {
        id: LibraryId::new(Namespace::Plex, "2").unwrap(),
    });
    assert!(!crate::meta_libraries::names_meta(&plex));
}

/// Only an address on the server's machine or network is local; a request
/// the server couldn't place is not.
#[test]
fn a_sign_in_request_is_local_only_from_the_server_s_network() {
    use crate::{AddressNetwork, DeviceSignInRequest};
    let from = |network| crate::DeviceAddress {
        address: "192.168.86.20".into(),
        network,
    };
    let request = |requested_from| DeviceSignInRequest {
        device_name: None,
        client_name: "spoolframe-tvos".into(),
        platform: spoolframe_types::Platform::Tvos,
        requested_at: spoolframe_types::serde_time::unix_seconds::from_wire(0),
        remember: false,
        requested_from,
    };
    assert_eq!(
        [
            from(AddressNetwork::Loopback).is_local(),
            from(AddressNetwork::Local).is_local(),
            from(AddressNetwork::Internet).is_local(),
            from(AddressNetwork::Unknown).is_local(),
            request(Some(from(AddressNetwork::Local))).is_local(),
            request(None).is_local(),
        ],
        [true, true, false, false, true, false]
    );
}

/// The download add-ons' names are promised to the apps: they never
/// change. Each request is of feature `spoolframe:download-addons` and
/// safe to send again; the subtitle comes back as `ReadSubtitle`'s does.
#[test]
fn the_download_addons_wire_names_are_fixed() {
    use crate::downloads::{AddonAudio, AddonSubtitle, DownloadAddonOptions};
    let film = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
    let options = Request::DownloadAddonOptions { id: film.clone() };
    let subtitle = Request::ReadTrackSubtitle {
        id: film.clone(),
        subtitle: 2,
        offset: 0,
        version: None,
    };
    let audio = Request::PrepareAudioAddon { id: film, audio: 1 };
    assert_eq!(
        [&options, &subtitle, &audio].map(|r| serde_json::to_value(r).unwrap()),
        [
            serde_json::json!({"type": "download_addon_options", "id": "plex:movie:1"}),
            serde_json::json!({
                "type": "read_track_subtitle", "id": "plex:movie:1",
                "subtitle": 2, "offset": 0, "version": null,
            }),
            serde_json::json!({"type": "prepare_audio_addon", "id": "plex:movie:1", "audio": 1}),
        ]
    );
    for request in [options, subtitle, audio] {
        round_trip(request.clone());
        assert_eq!(request.feature(), Some(crate::Feature::DownloadAddons));
        assert!(crate::policy::retry_safe(&request));
    }
    let reply = Reply::DownloadAddonOptions(DownloadAddonOptions {
        tracks: spoolframe_types::MediaTracks::default(),
        audio: vec![AddonAudio {
            track: 0,
            size: Some(380_000_000),
            left_out: None,
        }],
        subtitles: vec![AddonSubtitle {
            track: 1,
            left_out: Some("teletext cannot be read as text".into()),
        }],
    });
    let mut wire = serde_json::to_value(&reply).unwrap();
    assert!(wire["tracks"].is_object(), "{wire}");
    wire.as_object_mut().unwrap().remove("tracks");
    assert_eq!(
        wire,
        serde_json::json!({
            "type": "download_addon_options",
            "audio": [{"track": 0, "size": 380_000_000, "left_out": null}],
            "subtitles": [{"track": 1, "left_out": "teletext cannot be read as text"}],
        })
    );
    round_trip(reply);
}

/// The diagnostics' names are promised to the apps: they never change.
/// The request is of feature `spoolframe:diagnostics`, and never sent
/// again by itself: a second would be a second report.
#[test]
fn the_diagnostics_wire_names_are_fixed() {
    use crate::diagnostics::DiagnosticsReport;
    let request = Request::SendDiagnostics {
        report: DiagnosticsReport {
            device_model: "iPhone16,2".into(),
            os_name: "iOS".into(),
            os_version: "26.1".into(),
            app_name: "Spoolframe".into(),
            app_version: "1.4.0".into(),
            log: "12:00:01 play".into(),
            note: None,
        },
    };
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        serde_json::json!({
            "type": "send_diagnostics",
            "report": {
                "device_model": "iPhone16,2", "os_name": "iOS", "os_version": "26.1",
                "app_name": "Spoolframe", "app_version": "1.4.0",
                "log": "12:00:01 play", "note": null,
            },
        })
    );
    round_trip(request.clone());
    assert_eq!(request.feature(), Some(crate::Feature::Diagnostics));
    assert!(!crate::policy::retry_safe(&request));
    let reply = Reply::DiagnosticsSent { id: "r1".into() };
    assert_eq!(
        serde_json::to_value(&reply).unwrap(),
        serde_json::json!({"type": "diagnostics_sent", "id": "r1"})
    );
    round_trip(reply);
}

/// An item with nothing for a merged library encodes as it did before
/// `merge`: no such key, and a map of known length (a flattened struct
/// would make it one of unknown length, changing every item's bytes).
#[test]
fn an_item_without_merge_facts_encodes_as_before_them() {
    let bytes = codec::encode(&movie()).unwrap();
    assert!(!bytes.windows(5).any(|w| w == b"merge"));
    assert_eq!(bytes[0] & 0xE0, 0xA0, "a map");
    assert_ne!(bytes[0], 0xBF, "of known length");
}

#[test]
fn an_item_s_merge_facts_round_trip() {
    let Item::Movie(movie) = movie() else {
        unreachable!()
    };
    let item = Item::Movie(spoolframe_types::Movie {
        merge: spoolframe_types::MergeFacts {
            added_at: Some(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
            rating_tenths: Some(98),
            audience_rating_tenths: Some(94),
            rating_source: None,
            audience_rating_source: None,
            size: Some(4_100_000_000),
            external_ids: vec!["tmdb://348".into()],
        },
        ..movie
    });
    let back: Item = codec::decode(&codec::encode(&item).unwrap()).unwrap();
    assert_eq!(back, item);
}

/// The phone sign-in's names are promised to the apps: they never change.
/// The request is of feature `spoolframe:phone-sign-in`, and never sent
/// again by itself: a second would be a second sign-in pending for the TV.
#[test]
fn the_phone_sign_in_wire_names_are_fixed() {
    use spoolframe_types::Platform;
    let request = Request::OfferDeviceSignIn {
        device: "ab".repeat(32),
        device_name: "Living Room TV".into(),
        platform: Platform::Tvos,
        remember: true,
    };
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        serde_json::json!({
            "type": "offer_device_sign_in",
            "device": "ab".repeat(32),
            "device_name": "Living Room TV",
            "platform": "tvos",
            "remember": true,
        })
    );
    round_trip(request.clone());
    assert_eq!(request.feature(), Some(crate::Feature::PhoneSignIn));
    assert!(!crate::policy::retry_safe(&request));
    assert!(!request.is_pre_auth());
    let reply = Reply::DeviceSignInOffered {
        request: "r1".into(),
        expires_in_ms: 300_000,
    };
    assert_eq!(
        serde_json::to_value(&reply).unwrap(),
        serde_json::json!({
            "type": "device_sign_in_offered", "request": "r1", "expires_in_ms": 300_000,
        })
    );
    round_trip(reply);
}

/// `already_granted` is left out when false, so every other sign-in's
/// reply is as before, and an older server's reads as false.
#[test]
fn logged_in_says_already_granted_only_when_it_is() {
    let reply = |already_granted| Reply::LoggedIn {
        session: SessionId::from("s"),
        remembered: false,
        password_change_required: false,
        already_granted,
    };
    let keys = |reply: &Reply| -> Vec<String> {
        let value = ciborium::Value::serialized(reply).unwrap();
        let ciborium::Value::Map(fields) = value else {
            panic!("not a map: {value:?}");
        };
        fields
            .iter()
            .filter_map(|(k, _)| k.as_text().map(str::to_owned))
            .collect()
    };
    assert!(!keys(&reply(false)).contains(&"already_granted".to_owned()));
    assert!(keys(&reply(true)).contains(&"already_granted".to_owned()));
    let older = codec::encode(&reply(false)).unwrap();
    assert_eq!(codec::decode::<Reply>(&older).unwrap(), reply(false));
}

/// compat(0.19): an app before 0.20 writes its picture subtitle choice
/// as "text", which every save wrote whether chosen or not: the request
/// reaches the server with that marked, for the server to merge with the
/// choice it keeps.
#[test]
fn an_old_apps_text_choice_arrives_as_no_choice() {
    let mut old = serde_json::to_value(Request::SetTrackPreferences {
        preferences: TrackPreferences::default(),
    })
    .unwrap();
    let shown = old.to_string();
    let bitmap = [
        "/SetTrackPreferences/preferences/subtitles/bitmap",
        "/preferences/subtitles/bitmap",
    ]
    .into_iter()
    .find(|at| old.pointer(at).is_some())
    .unwrap_or_else(|| panic!("no bitmap in {shown}"));
    *old.pointer_mut(bitmap).unwrap() = "text".into();
    let bytes = codec::encode(&old).unwrap();
    match codec::decode::<Request>(&bytes).unwrap() {
        Request::SetTrackPreferences { preferences } => {
            assert_eq!(
                preferences.subtitles.bitmap,
                Some(spoolframe_types::BitmapPreference::LegacyText)
            )
        }
        other => panic!("not preferences: {other:?}"),
    }
}

/// Whether an app shows picture subtitles as read as text follows what
/// the server says is in effect: text for a user with no choice on a
/// server that reads everything, pictures for one who chose text on a
/// server that reads none; from a server before 0.20, the choice.
#[test]
fn reads_as_text_is_what_the_server_says_is_in_effect() {
    use spoolframe_types::BitmapPreference as P;
    let info = |choice, in_effect| TrackPreferencesInfo {
        preferences: {
            let mut p = TrackPreferences::default();
            p.subtitles.bitmap = choice;
            p
        },
        ocr_offered: true,
        bitmap_in_effect: in_effect,
    };
    assert!(info(None, Some(P::AsText)).reads_as_text());
    assert!(!info(Some(P::AsText), Some(P::Pictures)).reads_as_text());
    assert!(info(Some(P::AsText), None).reads_as_text());
    assert!(!info(None, None).reads_as_text());
}

/// A server before 0.20 answers its default, the old `text`, and no
/// `bitmap_in_effect`; it reads picture subtitles as text for that user,
/// so an app shows them as read as text, chosen as `as_text`.
#[test]
fn a_pre_0_20_servers_text_reads_as_text() {
    use spoolframe_types::BitmapPreference as P;
    let mut old = serde_json::json!({
        "preferences": serde_json::to_value(TrackPreferences::default()).unwrap(),
        "ocr_offered": true,
    });
    old["preferences"]["subtitles"]["bitmap"] = "text".into();
    let info: TrackPreferencesInfo = serde_json::from_value(old).unwrap();
    assert_eq!(info.bitmap_in_effect, None);
    assert!(info.reads_as_text());
    assert_eq!(info.bitmap_choice(), Some(P::AsText));
}

/// Removing a show from Next up (`spoolframe:next-up-remove`): each
/// request names the show and belongs to the feature; each change goes
/// with an operation id, the list is sent again as it is; the list
/// answers each blocked show, with the show itself when the server can
/// say.
#[test]
fn next_up_requests_belong_to_next_up_remove() {
    let show: MediaId = "plex:show:3".parse().unwrap();
    let hide = Request::HideShowFromNextUp { show: show.clone() };
    assert_eq!(
        serde_json::to_value(&hide).unwrap(),
        serde_json::json!({"type": "hide_show_from_next_up", "show": "plex:show:3"})
    );
    assert_eq!(
        serde_json::to_value(Request::ShowsBlockedFromNextUp).unwrap(),
        serde_json::json!({"type": "shows_blocked_from_next_up"})
    );
    for request in [
        hide,
        Request::UnhideShowFromNextUp { show: show.clone() },
        Request::BlockShowFromNextUp { show: show.clone() },
        Request::UnblockShowFromNextUp { show: show.clone() },
        Request::ShowsBlockedFromNextUp,
    ] {
        round_trip(request.clone());
        assert_eq!(request.feature(), Some(crate::Feature::NextUpRemove));
        // A change sent again could undo another device's later one, or
        // (a hide) start its run at the second's time: each goes with an
        // operation id, and a retry replays the first. The list is a read.
        let read = matches!(request, Request::ShowsBlockedFromNextUp);
        assert_eq!(crate::policy::retry_safe(&request), read, "{request:?}");
    }
    let blocked = Reply::ShowsBlockedFromNextUp {
        shows: vec![crate::next_up::BlockedShow {
            id: show,
            show: None,
            blocked_at: spoolframe_types::serde_time::unix_seconds::from_wire(1_700_000_000),
        }],
    };
    assert_eq!(
        serde_json::to_value(&blocked).unwrap(),
        serde_json::json!({
            "type": "shows_blocked_from_next_up",
            "shows": [{"id": "plex:show:3", "show": null, "blocked_at": 1_700_000_000}],
        })
    );
    round_trip(blocked);
    // `show` is required, as null when the server cannot say.
    let without: Result<crate::next_up::BlockedShow, _> =
        serde_json::from_value(serde_json::json!({"id": "plex:show:3", "blocked_at": 1}));
    assert!(without.is_err());
}

/// The four requests that took an operation id in 0.22 are sent again
/// only to a server that replays them: a 0.22 one or later. Every other
/// request is sent again as before.
#[test]
fn a_request_with_an_op_id_since_0_22_is_sent_again_only_to_a_0_22_server() {
    let download = Request::DownloadSubtitle {
        id: "plex:movie:1".parse().unwrap(),
        result: "opensubtitles:1".into(),
    };
    let block = Request::BlockShowFromNextUp {
        show: "plex:show:3".parse().unwrap(),
    };
    for request in [&download, &block] {
        assert!(!crate::policy::server_replays(request, "0.21.3"));
        assert!(!crate::policy::server_replays(request, "unknown"));
        assert!(crate::policy::server_replays(request, "0.22.0"));
        assert!(crate::policy::server_replays(
            request,
            "0.22.0-beta.1.gab12d3b"
        ));
        assert!(crate::policy::server_replays(request, "1.0.0"));
    }
    assert!(crate::policy::server_replays(&Request::Libraries, "0.20.0"));
}

/// S4's ids (playlist, download, invite, passkey, diagnostics, user) are
/// on the wire what they were as text: a copy of each changed request,
/// event and reply variant with `String` fields, tagged as the real
/// enums are, encodes to the same bytes as the real one, and each decodes
/// the other's. `UserSummary` stands for the structs: a field whose type
/// encodes as `String` leaves the struct's bytes as they were.
#[test]
fn s4_ids_encode_as_the_strings_did() {
    use crate::codec::same_wire;
    use crate::{PinState, PortableTie};
    use spoolframe_types::Role;

    #[derive(Serialize, serde::Deserialize, Debug, PartialEq)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum OldRequest {
        DeletePlaylist { id: String },
        PinPlaylist { id: String, position: u32 },
        DownloadStatus { ids: Vec<String> },
        CancelDownload { id: String },
        RevokeInvite { id: String },
        RemovePasskey { id: String },
        ResumeProfile { user_id: String },
    }
    let pairs: Vec<(OldRequest, Request)> = vec![
        (
            OldRequest::DeletePlaylist { id: "p1".into() },
            Request::DeletePlaylist { id: "p1".into() },
        ),
        (
            OldRequest::PinPlaylist {
                id: "p1".into(),
                position: 2,
            },
            Request::PinPlaylist {
                id: "p1".into(),
                position: 2,
            },
        ),
        (
            OldRequest::DownloadStatus {
                ids: vec!["d1".into(), "d2".into()],
            },
            Request::DownloadStatus {
                ids: vec!["d1".into(), "d2".into()],
            },
        ),
        (
            OldRequest::CancelDownload { id: "d1".into() },
            Request::CancelDownload { id: "d1".into() },
        ),
        // The empty id still decodes, to be answered NotFound.
        (
            OldRequest::RevokeInvite { id: String::new() },
            Request::RevokeInvite { id: "".into() },
        ),
        (
            OldRequest::RemovePasskey {
                id: "d2ViLTE".into(),
            },
            Request::RemovePasskey {
                id: "d2ViLTE".into(),
            },
        ),
        (
            OldRequest::ResumeProfile {
                user_id: "local:7".into(),
            },
            Request::ResumeProfile {
                user_id: "local:7".into(),
            },
        ),
    ];
    for (old, new) in &pairs {
        same_wire(old, new);
    }

    #[derive(Serialize, serde::Deserialize, Debug, PartialEq)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum OldEvent {
        PlaylistGone { id: String },
        ProfileRemoved { user: String },
        PinChanged { user: String, required: bool },
    }
    same_wire(
        &OldEvent::PlaylistGone { id: "p1".into() },
        &Event::PlaylistGone { id: "p1".into() },
    );
    same_wire(
        &OldEvent::ProfileRemoved {
            user: "local:7".into(),
        },
        &Event::ProfileRemoved {
            user: "local:7".into(),
        },
    );
    same_wire(
        &OldEvent::PinChanged {
            user: "local:7".into(),
            required: true,
        },
        &Event::PinChanged {
            user: "local:7".into(),
            required: true,
        },
    );

    #[derive(Serialize, serde::Deserialize, Debug, PartialEq)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum OldReply {
        DiagnosticsSent { id: String },
    }
    same_wire(
        &OldReply::DiagnosticsSent { id: "r1".into() },
        &Reply::DiagnosticsSent { id: "r1".into() },
    );

    #[derive(Serialize, serde::Deserialize, Debug, PartialEq)]
    struct OldUserSummary {
        user_id: String,
        username: String,
        display_name: String,
        role: Role,
        locked: bool,
        pin: Option<PinState>,
        portable: Vec<PortableTie>,
    }
    same_wire(
        &OldUserSummary {
            user_id: "local:7".into(),
            username: "alice".into(),
            display_name: "Alice".into(),
            role: Role::Consumer,
            locked: false,
            pin: None,
            portable: Vec::new(),
        },
        &UserSummary {
            user_id: "local:7".into(),
            username: "alice".into(),
            display_name: "Alice".into(),
            role: Role::Consumer,
            locked: false,
            pin: None,
            portable: Vec::new(),
        },
    );
}
