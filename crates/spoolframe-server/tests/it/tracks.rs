//! Track preferences and the server's choice of tracks (P1-20) over a real
//! Iroh connection: that preferences reach the plan, and that a sent
//! selection is used as it is. The choosing itself is tested in
//! `tracks::tests`. Episodes 12 and 13 are probed as Brooklyn Nine-Nine
//! S07E01: English audio description before the main English 5.1, and an
//! "SDH" subtitle as the only English one.

use spoolframe_protocol::{
    ChosenTracks, Reply, Request, Response, Selection, SessionId, TrackPreferencesInfo, TrackReason,
};
use spoolframe_types::preferences::DEVICE_LANGUAGE;
use spoolframe_types::{
    MediaId, MediaKind, Namespace, SdhPreference, SubtitleMode, SubtitleRole, TrackPreferences,
};

use crate::support::{TestClient, TestServer, mkv_capabilities};

fn episode(key: &str) -> MediaId {
    MediaId::new(Namespace::Plex, MediaKind::Episode, key).unwrap()
}

/// A server with alice, both episodes written, and a client signed in as
/// her.
async fn ready(test: &str) -> (TestServer, TestClient, SessionId) {
    let server = TestServer::start(test).await;
    server.write_episode("12");
    server.write_episode("13");
    server.add_user("alice", "correct horse", None).await;
    let client = signed_in(&server, "alice", "correct horse").await;
    (server, client.0, client.1)
}

async fn signed_in(server: &TestServer, user: &str, password: &str) -> (TestClient, SessionId) {
    let client = server.client().await;
    client.hello_with(None, Some(mkv_capabilities())).await;
    let session = client.login(user, password).await;
    (client, session)
}

/// The tracks the server chooses for `id`, with no selection.
async fn chosen(client: &TestClient, session: &SessionId, id: &MediaId) -> ChosenTracks {
    let request = Request::PlaybackPlan {
        id: id.clone(),
        selection: None,
        bitmap: Default::default(),
        display: None,
    };
    match client.call(Some(session), request).await {
        Response::Ok(Reply::PlaybackPlan {
            chosen: Some(chosen),
            ..
        }) => chosen,
        other => panic!("no choice: {other:?}"),
    }
}

/// A client signed in as alice, whose `Hello` says `language`.
async fn speaking(server: &TestServer, language: Option<&str>) -> (TestClient, SessionId) {
    let client = server.client().await;
    client
        .hello_speaking(mkv_capabilities(), &[], language)
        .await;
    let session = client.login("alice", "correct horse").await;
    (client, session)
}

/// The language of the audio track chosen for episode 12.
async fn heard(client: &TestClient, session: &SessionId) -> (Option<String>, TrackReason) {
    let chosen = chosen(client, session, &episode("12")).await;
    let Response::Ok(Reply::Tracks(tracks)) = client
        .call(Some(session), Request::Tracks { id: episode("12") })
        .await
    else {
        panic!("no tracks");
    };
    let picked = chosen.selection.audio.unwrap() as usize;
    (tracks.audio[picked].language.clone(), chosen.audio)
}

/// The device's language is no stand-in for preferences: a German TV
/// with nothing saved plays the file's default, as any other device.
#[tokio::test]
async fn with_nothing_saved_the_file_s_default_plays() {
    let (server, _, _) = ready("tracks-device-language").await;
    let (tv, on_tv) = speaking(&server, Some("de-DE")).await;
    assert_eq!(
        heard(&tv, &on_tv).await,
        (Some("eng".into()), TrackReason::FileDefault)
    );
    tv.close().await;
}

/// `device` is kept as it is, one setting for the user, and each device
/// hears its own language: a German TV German, one that says none the
/// file's default.
#[tokio::test]
async fn saved_device_audio_goes_by_each_connection_s_language() {
    let (server, _, _) = ready("tracks-device-saved").await;
    let (tv, on_tv) = speaking(&server, Some("de-DE")).await;
    let (phone, on_phone) = speaking(&server, None).await;
    let mut preferences = TrackPreferences::default();
    preferences.audio.languages = vec![DEVICE_LANGUAGE.into()];
    preferences.subtitles.languages = vec![DEVICE_LANGUAGE.into()];
    done(
        &tv,
        &on_tv,
        Request::SetTrackPreferences {
            preferences: preferences.clone(),
        },
    )
    .await;
    assert_eq!(
        heard(&tv, &on_tv).await,
        (Some("ger".into()), TrackReason::Preferences)
    );
    assert_eq!(
        heard(&phone, &on_phone).await,
        (Some("eng".into()), TrackReason::FileDefault)
    );
    let Response::Ok(Reply::TrackPreferences(info)) =
        tv.call(Some(&on_tv), Request::GetTrackPreferences).await
    else {
        panic!("no preferences");
    };
    assert_eq!(info.preferences, preferences);
    tv.close().await;
    phone.close().await;
}

/// `ClientOptions::language` reaches `Hello`.
#[tokio::test]
async fn an_app_s_language_is_said_by_the_sdk() {
    use std::sync::Arc;

    use spoolframe_client_sdk::{Client, ClientOptions, Device, MemoryStorage};

    let (server, _, _) = ready("tracks-sdk-language").await;
    let options = ClientOptions {
        lan_discovery: false,
        language: Some("de-DE".into()),
        ..ClientOptions::default()
    };
    let device = Device {
        name: "TV".into(),
        client_name: "sdk-test".into(),
        client_version: "0".into(),
        platform: spoolframe_client_sdk::types::Platform::Android,
        capabilities: mkv_capabilities(),
    };
    let client = Client::open_with_options(Arc::new(MemoryStorage::default()), device, options)
        .await
        .unwrap();
    let session = crate::federation::app::sign_in(&client, &server, "alice").await;
    let mut preferences = TrackPreferences::default();
    preferences.audio.languages = vec![DEVICE_LANGUAGE.into()];
    session.set_track_preferences(&preferences).await.unwrap();
    let plan = session.playback_plan(&episode("12"), None).await.unwrap();
    assert_eq!(plan.chosen.map(|c| c.audio), Some(TrackReason::Preferences));
    client.close().await;
}

#[tokio::test]
async fn an_older_client_that_says_no_language_gets_the_file_s_default() {
    let (server, _, _) = ready("tracks-no-language").await;
    let (tv, on_tv) = speaking(&server, None).await;
    assert_eq!(
        heard(&tv, &on_tv).await,
        (Some("eng".into()), TrackReason::FileDefault)
    );
    tv.close().await;
}

async fn done(client: &TestClient, session: &SessionId, request: Request) {
    assert_eq!(
        client.call(Some(session), request).await,
        Response::Ok(Reply::Done)
    );
}

fn always_english() -> TrackPreferences {
    let mut p = TrackPreferences::default();
    p.audio.languages = vec!["eng".into()];
    p.subtitles.mode = SubtitleMode::Always;
    p.subtitles.languages = vec!["eng".into()];
    p.subtitles.sdh = SdhPreference::Accept;
    p
}

/// Position of the SDH subtitle in the B99 fixture.
async fn sdh(client: &TestClient, session: &SessionId) -> u32 {
    let Response::Ok(Reply::Tracks(tracks)) = client
        .call(Some(session), Request::Tracks { id: episode("12") })
        .await
    else {
        panic!("no tracks");
    };
    tracks
        .subtitles
        .iter()
        .position(|s| s.role == SubtitleRole::Sdh)
        .unwrap() as u32
}

#[tokio::test]
async fn preferences_set_on_one_device_choose_on_another() {
    let (server, laptop, on_laptop) = ready("tracks-two-devices").await;
    done(
        &laptop,
        &on_laptop,
        Request::SetTrackPreferences {
            preferences: always_english(),
        },
    )
    .await;

    let (tv, on_tv) = signed_in(&server, "alice", "correct horse").await;
    assert_eq!(
        tv.call(Some(&on_tv), Request::GetTrackPreferences).await,
        Response::Ok(Reply::TrackPreferences(TrackPreferencesInfo {
            preferences: always_english(),
            ocr_offered: false,
            bitmap_in_effect: Some(spoolframe_types::BitmapPreference::Pictures),
        }))
    );
    let chosen = chosen(&tv, &on_tv, &episode("12")).await;
    assert_eq!(chosen.selection.subtitle, Some(sdh(&tv, &on_tv).await));
    assert_eq!(chosen.subtitle, TrackReason::Preferences);
    laptop.close().await;
    tv.close().await;
    server.stop().await;
}

#[tokio::test]
async fn an_explicit_selection_is_used_as_sent() {
    let (server, client, alice) = ready("tracks-explicit").await;
    let request = Request::PlaybackPlan {
        id: episode("12"),
        selection: Some(Selection {
            audio: Some(1),
            subtitle: None,
        }),
        bitmap: Default::default(),
        display: None,
    };
    let Response::Ok(Reply::PlaybackPlan { chosen, .. }) = client.call(Some(&alice), request).await
    else {
        panic!("no plan");
    };
    assert_eq!(chosen, None);
    client.close().await;
    server.stop().await;
}

/// A device that plays the stand-in episodes as they are.
fn plays_anything() -> spoolframe_types::ClientCapabilities {
    use spoolframe_types::{AudioCodec, VideoCodec};
    let mut caps = mkv_capabilities();
    caps.video.extend([VideoCodec::H264]);
    caps.audio.extend([AudioCodec::Aac, AudioCodec::Ac3]);
    caps
}

/// Episode `id` started with no selection: the tracks the server chose.
async fn started_with(
    client: &TestClient,
    session: &SessionId,
    id: &MediaId,
) -> (spoolframe_protocol::PlaybackHandle, ChosenTracks) {
    let request = Request::StartPlayback {
        id: id.clone(),
        selection: None,
        start_ms: None,
        bitmap: Default::default(),
        quality: Default::default(),
        display: None,
        capabilities: Some(plays_anything()),
        onward_share: None,
        source: None,
    };
    match client.call(Some(session), request).await {
        Response::Ok(Reply::PlaybackStarted {
            handle,
            chosen: Some(chosen),
            ..
        }) => (handle, chosen),
        other => panic!("playback did not start: {other:?}"),
    }
}

/// Change the playing subtitle to `subtitle`, then stop.
async fn change_subtitle_and_stop(
    client: &TestClient,
    session: &SessionId,
    handle: spoolframe_protocol::PlaybackHandle,
    subtitle: Option<u32>,
) {
    let changed = client
        .call(
            Some(session),
            Request::ChangeSubtitle {
                handle: handle.clone(),
                subtitle,
                bitmap: Default::default(),
                position_ms: 0,
                display: None,
                onward_share: None,
            },
        )
        .await;
    assert!(
        matches!(changed, Response::Ok(Reply::PlaybackChanged { .. })),
        "{changed:?}"
    );
    let _ = client
        .call(Some(session), Request::StopPlayback { handle })
        .await;
}

/// A subtitle picked mid-play is the person's pick for the item: a new
/// start of the same episode plays it.
#[tokio::test]
async fn a_subtitle_changed_mid_play_is_picked_at_the_next_start() {
    let (server, client, alice) = ready("tracks-changed-mid-play").await;
    let sdh = sdh(&client, &alice).await;
    let (handle, first) = started_with(&client, &alice, &episode("12")).await;
    assert_ne!(first.selection.subtitle, Some(sdh));
    change_subtitle_and_stop(&client, &alice, handle, Some(sdh)).await;

    let (_, again) = started_with(&client, &alice, &episode("12")).await;
    assert_eq!(again.selection.subtitle, Some(sdh));
    assert_eq!(again.subtitle, TrackReason::Override);
    client.close().await;
    server.stop().await;
}

/// Picked on one episode, the subtitle goes with the series: the next
/// episode starts with it.
#[tokio::test]
async fn a_subtitle_changed_on_one_episode_carries_to_the_next() {
    let (server, client, alice) = ready("tracks-changed-carries").await;
    let sdh = sdh(&client, &alice).await;
    let (handle, _) = started_with(&client, &alice, &episode("12")).await;
    change_subtitle_and_stop(&client, &alice, handle, Some(sdh)).await;

    let (_, next) = started_with(&client, &alice, &episode("13")).await;
    assert_eq!(next.selection.subtitle, Some(sdh));
    assert_eq!(next.subtitle, TrackReason::Override);
    client.close().await;
    server.stop().await;
}

/// Turning subtitles off mid-play saves "off".
#[tokio::test]
async fn subtitles_turned_off_mid_play_stay_off() {
    let (server, client, alice) = ready("tracks-changed-off").await;
    done(
        &client,
        &alice,
        Request::SetTrackPreferences {
            preferences: always_english(),
        },
    )
    .await;
    let (handle, first) = started_with(&client, &alice, &episode("12")).await;
    assert!(first.selection.subtitle.is_some());
    change_subtitle_and_stop(&client, &alice, handle, None).await;

    let (_, next) = started_with(&client, &alice, &episode("13")).await;
    assert_eq!(next.selection.subtitle, None);
    assert_eq!(next.subtitle, TrackReason::Override);
    client.close().await;
    server.stop().await;
}

/// A `ChangeSubtitle` to the subtitle already showing, as the SDK sends
/// when its timing changes, is no pick: nothing is saved, and the next
/// episode still goes by the person's preferences.
#[tokio::test]
async fn a_subtitle_changed_to_the_one_showing_saves_no_pick() {
    let (server, client, alice) = ready("tracks-changed-same").await;
    done(
        &client,
        &alice,
        Request::SetTrackPreferences {
            preferences: always_english(),
        },
    )
    .await;
    let (handle, first) = started_with(&client, &alice, &episode("12")).await;
    assert_eq!(first.subtitle, TrackReason::Preferences);
    change_subtitle_and_stop(&client, &alice, handle, first.selection.subtitle).await;

    let (_, next) = started_with(&client, &alice, &episode("13")).await;
    assert_eq!(next.subtitle, TrackReason::Preferences);
    client.close().await;
    server.stop().await;
}

/// Only the subtitle changed: the audio part of the series' pick stays
/// as it was.
#[tokio::test]
async fn a_subtitle_changed_mid_play_keeps_the_audio_pick() {
    let (server, client, alice) = ready("tracks-changed-keeps-audio").await;
    done(
        &client,
        &alice,
        Request::SetTrackOverride {
            id: episode("12"),
            selection: Selection {
                audio: Some(1),
                subtitle: None,
            },
        },
    )
    .await;
    let sdh = sdh(&client, &alice).await;
    let (handle, first) = started_with(&client, &alice, &episode("12")).await;
    assert_eq!(first.selection.audio, Some(1));
    change_subtitle_and_stop(&client, &alice, handle, Some(sdh)).await;

    let (_, next) = started_with(&client, &alice, &episode("13")).await;
    assert_eq!(next.selection.audio, Some(1));
    assert_eq!(next.audio, TrackReason::Override);
    assert_eq!(next.selection.subtitle, Some(sdh));
    client.close().await;
    server.stop().await;
}

/// A client signed in as alice whose `Hello` names
/// `spoolframe:change-audio`.
async fn changing_audio(server: &TestServer) -> (TestClient, SessionId) {
    let client = server.client().await;
    client
        .hello_able(
            mkv_capabilities(),
            spoolframe_protocol::Feature::ChangeAudio.into(),
        )
        .await;
    let session = client.login("alice", "correct horse").await;
    (client, session)
}

/// `ChangeAudio` to `audio` at 0, answered.
async fn change_audio(
    client: &TestClient,
    session: &SessionId,
    handle: &spoolframe_protocol::PlaybackHandle,
    audio: u32,
) -> Response {
    client
        .call(
            Some(session),
            Request::ChangeAudio {
                handle: handle.clone(),
                audio,
                bitmap: Default::default(),
                position_ms: 0,
                display: None,
                onward_share: None,
            },
        )
        .await
}

/// Change the playing audio to `audio`, then stop.
async fn change_audio_and_stop(
    client: &TestClient,
    session: &SessionId,
    handle: spoolframe_protocol::PlaybackHandle,
    audio: u32,
) {
    let changed = change_audio(client, session, &handle, audio).await;
    assert!(
        matches!(changed, Response::Ok(Reply::PlaybackChanged { .. })),
        "{changed:?}"
    );
    let _ = client
        .call(Some(session), Request::StopPlayback { handle })
        .await;
}

/// The audio track episode 12 does not start with.
fn other_audio(first: &ChosenTracks) -> u32 {
    match first.selection.audio {
        Some(0) => 1,
        _ => 0,
    }
}

/// An audio track picked mid-play is the person's pick for the item: a
/// new start of the same episode plays it.
#[tokio::test]
async fn an_audio_change_mid_play_is_picked_at_the_next_start() {
    let (server, first_client, _) = ready("tracks-audio-mid-play").await;
    first_client.close().await;
    let (client, alice) = changing_audio(&server).await;
    let (handle, first) = started_with(&client, &alice, &episode("12")).await;
    let other = other_audio(&first);
    change_audio_and_stop(&client, &alice, handle, other).await;

    let (_, again) = started_with(&client, &alice, &episode("12")).await;
    assert_eq!(again.selection.audio, Some(other));
    assert_eq!(again.audio, TrackReason::Override);
    client.close().await;
    server.stop().await;
}

/// Picked on one episode, the audio goes with the series.
#[tokio::test]
async fn an_audio_change_on_one_episode_carries_to_the_next() {
    let (server, first_client, _) = ready("tracks-audio-carries").await;
    first_client.close().await;
    let (client, alice) = changing_audio(&server).await;
    let (handle, first) = started_with(&client, &alice, &episode("12")).await;
    let other = other_audio(&first);
    change_audio_and_stop(&client, &alice, handle, other).await;

    let (_, next) = started_with(&client, &alice, &episode("13")).await;
    assert_eq!(next.selection.audio, Some(other));
    assert_eq!(next.audio, TrackReason::Override);
    client.close().await;
    server.stop().await;
}

/// Only the audio changed: the subtitle part of the series' pick stays.
#[tokio::test]
async fn an_audio_change_mid_play_keeps_the_subtitle_pick() {
    let (server, first_client, _) = ready("tracks-audio-keeps-subtitle").await;
    first_client.close().await;
    let (client, alice) = changing_audio(&server).await;
    let sdh = sdh(&client, &alice).await;
    done(
        &client,
        &alice,
        Request::SetTrackOverride {
            id: episode("12"),
            selection: Selection {
                audio: None,
                subtitle: Some(sdh),
            },
        },
    )
    .await;
    let (handle, first) = started_with(&client, &alice, &episode("12")).await;
    assert_eq!(first.selection.subtitle, Some(sdh));
    let other = other_audio(&first);
    change_audio_and_stop(&client, &alice, handle, other).await;

    let (_, next) = started_with(&client, &alice, &episode("13")).await;
    assert_eq!(next.selection.subtitle, Some(sdh));
    assert_eq!(next.subtitle, TrackReason::Override);
    assert_eq!(next.selection.audio, Some(other));
    client.close().await;
    server.stop().await;
}

/// A client that did not name `spoolframe:change-audio` is told the
/// server does not do it, and nothing is remembered.
#[tokio::test]
async fn an_audio_change_without_the_feature_is_unsupported() {
    let (server, client, alice) = ready("tracks-audio-unsupported").await;
    let (handle, first) = started_with(&client, &alice, &episode("12")).await;
    let other = other_audio(&first);
    let answer = change_audio(&client, &alice, &handle, other).await;
    assert!(
        matches!(
            answer,
            Response::Err(spoolframe_protocol::Error::Unsupported { .. })
        ),
        "{answer:?}"
    );
    let _ = client
        .call(Some(&alice), Request::StopPlayback { handle })
        .await;
    let (_, again) = started_with(&client, &alice, &episode("12")).await;
    assert_ne!(again.audio, TrackReason::Override);
    client.close().await;
    server.stop().await;
}

/// An audio track the item does not have is refused, and nothing is
/// remembered.
#[tokio::test]
async fn an_audio_change_to_a_track_the_item_lacks_is_refused() {
    let (server, first_client, _) = ready("tracks-audio-no-track").await;
    first_client.close().await;
    let (client, alice) = changing_audio(&server).await;
    let (handle, _) = started_with(&client, &alice, &episode("12")).await;
    let answer = change_audio(&client, &alice, &handle, 99).await;
    assert!(
        matches!(
            answer,
            Response::Err(spoolframe_protocol::Error::InvalidInput { .. })
        ),
        "{answer:?}"
    );
    client.close().await;
    server.stop().await;
}
