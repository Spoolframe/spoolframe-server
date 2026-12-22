//! An admin's sensitive changes need a recent sign-in (PX-10, PX-09
//! finding 3): what could take over an account or the server, from an
//! admin session left open or a stolen cookie, as `me.*` already does.

use jsonrpsee::core::ClientError;
use jsonrpsee::ws_client::WsClient;
use serde_json::json;
use spoolframe_admin_api::{AdminApiClient, Credentials, MeApiClient, NewUser, Role, error_code};

use crate::admin::code;
use crate::settings::served;

/// A provider to set a client secret for.
const FILE: &str = r#"
    admin { public_url = "https://media.example.org"; }
    auth { oidc [
        { name = "Pocket ID"; issuer = "https://id.example.org"; client_id = "spoolframe"; },
    ] }
"#;

/// Make every session of `username` signed in an hour ago.
pub(crate) async fn age(dir: &std::path::Path, username: &str) {
    let pool = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new().filename(dir.join("spoolframe.db")),
    )
    .await
    .unwrap();
    sqlx::query(
        "UPDATE sessions SET authenticated_at = authenticated_at - 3600 \
         WHERE user_id = (SELECT id FROM users WHERE username = ?1)",
    )
    .bind(username)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
}

fn user(username: &str, role: Role) -> NewUser {
    NewUser {
        username: username.into(),
        display_name: None,
        password: "battery staple".into(),
        role,
    }
}

/// Every call the rule covers, each with the outcome it had.
async fn sensitive(root: &WsClient) -> Vec<(&'static str, Option<i32>)> {
    fn outcome<T>(r: Result<T, ClientError>) -> Option<i32> {
        r.err().map(code)
    }
    let bob = || "bob".to_owned();
    vec![
        (
            "userSetPassword",
            outcome(
                root.user_set_password(Credentials {
                    username: bob(),
                    password: "new password".into(),
                })
                .await,
            ),
        ),
        (
            "userRemovePasskey",
            outcome(root.user_remove_passkey(bob(), "cred".into()).await),
        ),
        (
            "userRemovePassword",
            outcome(root.user_remove_password(bob()).await),
        ),
        ("userClearPin", outcome(root.user_clear_pin(bob()).await)),
        (
            "userSetDeviceTrust",
            outcome(
                root.user_set_device_trust(bob(), "ab".repeat(32), true, false)
                    .await,
            ),
        ),
        (
            "userForgetDevice",
            outcome(root.user_forget_device(bob(), "ab".repeat(32)).await),
        ),
        (
            "userSetPinRequired(false)",
            outcome(
                root.user_set_pin_required(bob(), "ab".repeat(32), false)
                    .await,
            ),
        ),
        (
            "userSsoUnlink",
            outcome(
                root.user_sso_unlink(bob(), "https://id.example.org".into())
                    .await,
            ),
        ),
        // P7-04: severing a tie takes a way back to the account away.
        (
            "userUntie",
            outcome(root.user_untie(bob(), "ab".repeat(32)).await),
        ),
        (
            "userAdd(admin)",
            outcome(root.user_add(user("carol", Role::Admin)).await),
        ),
        (
            "userSetRole(admin)",
            outcome(root.user_set_role(bob(), Role::Admin).await),
        ),
        (
            "settingSet(admin.*)",
            outcome(
                root.setting_set("admin.public_url".into(), json!("https://tv.example.org"))
                    .await,
            ),
        ),
        (
            "settingUnset(admin.*)",
            outcome(root.setting_unset("admin.public_url".into()).await),
        ),
        (
            "settingSet(auth.*)",
            outcome(root.setting_set("auth.oidc".into(), json!([])).await),
        ),
        (
            "settingUnset(auth.*)",
            outcome(root.setting_unset("auth.oidc".into()).await),
        ),
        // PX-11 finding 34: the programs the server runs, and whether
        // they are confined.
        (
            "settingSet(media.*)",
            outcome(root.setting_set("media.sandbox".into(), json!("off")).await),
        ),
        (
            "settingUnset(media.*)",
            outcome(root.setting_unset("media.ffmpeg".into()).await),
        ),
        (
            "ssoSetClientSecret",
            outcome(
                root.sso_set_client_secret("Pocket ID".into(), Some("s3cr3t".into()))
                    .await,
            ),
        ),
        (
            "ssoForgetUnusedClientSecret",
            outcome(
                root.sso_forget_unused_client_secret("Pocket ID".into())
                    .await,
            ),
        ),
        (
            "plexServerSetToken",
            outcome(
                root.plex_server_set_token("nas".into(), "token".into())
                    .await,
            ),
        ),
        // Finding 44: every other way to the first server's token.
        (
            "settingSet(plex.token)",
            outcome(root.setting_set("plex.token".into(), json!("token")).await),
        ),
        (
            "settingUnset(plex.token)",
            outcome(root.setting_unset("plex.token".into()).await),
        ),
        (
            "plexServerTokenFromAccount",
            outcome(root.plex_server_token_from_account("plex".into()).await),
        ),
        (
            "plexAccountTokenUse",
            outcome(
                root.plex_account_token_use("http://10.9.9.9:32400".into())
                    .await,
            ),
        ),
        (
            "plexPinCheck(keepToken)",
            outcome(root.plex_pin_check(78, true).await),
        ),
        // Finding 47: where a kept token is sent. The first server's
        // address, and every other server's (one key with their names
        // and paths).
        (
            "settingSet(plex.url)",
            outcome(
                root.setting_set("plex.url".into(), json!("http://10.9.9.9:32400"))
                    .await,
            ),
        ),
        (
            "settingUnset(plex.url)",
            outcome(root.setting_unset("plex.url".into()).await),
        ),
        (
            "settingSet(plex.servers)",
            outcome(
                root.setting_set(
                    "plex.servers".into(),
                    json!([{ "id": "nas", "url": "http://10.9.9.9:32400" }]),
                )
                .await,
            ),
        ),
        (
            "settingUnset(plex.servers)",
            outcome(root.setting_unset("plex.servers".into()).await),
        ),
        // Finding 57: what file is read and sent as the first server's
        // token.
        (
            "settingSet(plex.token_file)",
            outcome(
                root.setting_set("plex.token_file".into(), json!("/etc/hostname"))
                    .await,
            ),
        ),
        (
            "settingUnset(plex.token_file)",
            outcome(root.setting_unset("plex.token_file".into()).await),
        ),
        // Finding 56: where every span, metric and log record is sent,
        // and the secret headers sent with them.
        (
            "settingSet(telemetry.otlp.endpoint)",
            outcome(
                root.setting_set(
                    "telemetry.otlp.endpoint".into(),
                    json!("http://10.9.9.9:4317"),
                )
                .await,
            ),
        ),
        (
            "settingUnset(telemetry.otlp.endpoint)",
            outcome(root.setting_unset("telemetry.otlp.endpoint".into()).await),
        ),
        (
            "settingSet(telemetry.otlp.headers)",
            outcome(
                root.setting_set(
                    "telemetry.otlp.headers".into(),
                    json!({ "authorization": "Bearer x" }),
                )
                .await,
            ),
        ),
        // Finding 61: where signed-in devices are told to connect, and
        // so where they reveal their addresses. Each is taken out, then
        // set, so a change that got through would still show after.
        (
            "settingUnset(network.wan)",
            outcome(root.setting_unset("network.wan".into()).await),
        ),
        (
            "settingSet(network.wan)",
            outcome(
                root.setting_set(
                    "network.wan".into(),
                    json!({ "static": ["203.0.114.7:7420"], "mapped_port": false }),
                )
                .await,
            ),
        ),
        (
            "settingUnset(network.announce.add)",
            outcome(root.setting_unset("network.announce.add".into()).await),
        ),
        (
            "settingSet(network.announce.add)",
            outcome(
                root.setting_set("network.announce.add".into(), json!(["203.0.114.7"]))
                    .await,
            ),
        ),
        (
            "settingUnset(network.port)",
            outcome(root.setting_unset("network.port".into()).await),
        ),
        (
            "settingSet(network.port)",
            outcome(root.setting_set("network.port".into(), json!(7421)).await),
        ),
        (
            "settingSet(http_playback.listen)",
            outcome(
                root.setting_set("http_playback.listen".into(), json!("0.0.0.0:7422"))
                    .await,
            ),
        ),
        (
            "settingSet(http_playback.address)",
            outcome(
                root.setting_set("http_playback.address".into(), json!("tv.example.org"))
                    .await,
            ),
        ),
        (
            "settingUnset(http_playback.listen)",
            outcome(root.setting_unset("http_playback.listen".into()).await),
        ),
        // PX-42: an authorization server whose tokens act for users.
        (
            "settingSet(mcp.enabled)",
            outcome(root.setting_set("mcp.enabled".into(), json!(true)).await),
        ),
        // Every device connected drops, and a server started by hand runs
        // whatever binary is now at its path. Nothing in these tests
        // starts it again: it is only asked for.
        ("restart", outcome(root.restart().await)),
        // PX-33: what the config file says, applied without the web UI's
        // checks of who asked for each change.
        ("configReload", outcome(root.config_reload().await)),
        // The first server added keeps a token set before it (the
        // wizard's), so adding it says where that token goes. Nothing
        // answers at port 1: a confirmed session is refused at once.
        (
            "plexServerAdd(first)",
            outcome(
                root.plex_server_add("http://127.0.0.1:1".into(), None)
                    .await,
            ),
        ),
    ]
}

/// Settings' Sensitive block (the settings redesign): each of its
/// settings asks an old session to confirm it's you before it saves, so
/// the block's Save always ends in "Confirm it's you".
#[tokio::test]
async fn every_setting_of_the_sensitive_block_needs_a_recent_sign_in() {
    let (_addr, root, dir) = served("recent-admin-block", FILE).await;
    age(dir.as_ref(), "root").await;
    for (key, value) in [
        ("admin.insecure_cookies", json!(true)),
        ("admin.trusted_proxies", json!(["10.10.0.2"])),
        ("admin.public_url", json!("https://tv.example.org")),
        ("media.sandbox", json!("off")),
        ("network.wan", json!({ "static": ["198.51.100.7:7420"] })),
        ("mcp.enabled", json!(true)),
        ("experimental.federation", json!(true)),
    ] {
        let err = root.setting_set(key.into(), value).await.unwrap_err();
        assert_eq!(code(err), error_code::RECENT_SIGN_IN_REQUIRED, "{key}");
    }
}

/// The whole list of libraries, set or unset through the settings, needs
/// a recent sign-in, as removing one source or changing its sharing
/// does.
#[tokio::test]
async fn the_libraries_setting_needs_a_recent_sign_in() {
    let (_addr, root, dir) = served("recent-admin-libraries", FILE).await;
    age(dir.as_ref(), "root").await;
    let set = root
        .setting_set("libraries".into(), json!([]))
        .await
        .unwrap_err();
    assert_eq!(code(set), error_code::RECENT_SIGN_IN_REQUIRED);
    let unset = root.setting_unset("libraries".into()).await.unwrap_err();
    assert_eq!(code(unset), error_code::RECENT_SIGN_IN_REQUIRED);
}

/// Signed in an hour ago, an admin's sensitive calls are refused with
/// `RECENT_SIGN_IN_REQUIRED`, and none of them happens.
#[tokio::test]
async fn an_old_admin_session_cannot_make_sensitive_changes() {
    let (_addr, root, dir) = served("recent-admin-old", FILE).await;
    root.user_add(user("bob", Role::Consumer)).await.unwrap();
    age(dir.as_ref(), "root").await;
    let before = root.settings().await.unwrap();

    for (call, outcome) in sensitive(&root).await {
        assert_eq!(outcome, Some(error_code::RECENT_SIGN_IN_REQUIRED), "{call}");
    }
    let settings = root.settings().await.unwrap();
    for key in [
        "plex.token",
        "plex.url",
        "plex.servers",
        "plex.token_file",
        "telemetry.otlp.endpoint",
        "telemetry.otlp.headers",
        "http_playback.listen",
        "http_playback.address",
    ] {
        let entry = settings.entries.iter().find(|e| e.key == key);
        assert!(entry.is_some_and(|e| !e.set), "{entry:?}");
    }
    // Some have defaults, so each is as it was.
    for key in [
        "network.wan",
        "network.announce.add",
        "network.port",
        "mcp.enabled",
    ] {
        let entry =
            |s: &spoolframe_admin_api::Settings| s.entries.iter().find(|e| e.key == key).cloned();
        assert!(entry(&before).is_some(), "{key}");
        assert_eq!(entry(&settings), entry(&before), "{key}");
    }
    let users = root.user_list().await.unwrap();
    assert!(users.iter().all(|u| u.username != "carol"), "{users:?}");
    assert!(
        users
            .iter()
            .any(|u| u.username == "bob" && u.role == Role::Consumer)
    );
}

/// What cannot take anything over still works from an old session.
#[tokio::test]
async fn an_old_admin_session_still_makes_the_other_changes() {
    let (_addr, root, dir) = served("recent-admin-other", FILE).await;
    root.user_add(user("bob", Role::Consumer)).await.unwrap();
    age(dir.as_ref(), "root").await;

    root.user_add(user("dave", Role::Consumer)).await.unwrap();
    root.user_set_role("bob".into(), Role::Consumer)
        .await
        .unwrap();
    root.setting_set("watch.watched_percent".into(), json!(85))
        .await
        .unwrap();
    let asked = root
        .user_set_pin_required("bob".into(), "ab".repeat(32), true)
        .await;
    assert_ne!(
        asked.err().map(code),
        Some(error_code::RECENT_SIGN_IN_REQUIRED)
    );
    // Signing in with Plex only to add servers keeps no token.
    let signed_in = root.plex_pin_check(78, false).await;
    assert_ne!(
        signed_in.err().map(code),
        Some(error_code::RECENT_SIGN_IN_REQUIRED)
    );
    // A name sends nothing anywhere, and paths send no token to a new
    // place (finding 47). No Plex is set up here, so each fails on its own
    // checks, not on the sign-in's age. Removing a server removes its
    // sources, and asks for a recent sign-in (P9-12).
    for (call, outcome) in [
        (
            "settingSet(plex.name)",
            root.setting_set("plex.name".into(), json!("Den"))
                .await
                .err(),
        ),
        (
            "plexServerSetPaths",
            root.plex_server_set_paths("nas".into(), Vec::new())
                .await
                .err(),
        ),
    ] {
        assert_ne!(
            outcome.map(code),
            Some(error_code::RECENT_SIGN_IN_REQUIRED),
            "{call}"
        );
    }
}

/// Confirmed again, as the web UI's "Confirm it's you" does, the same
/// session gets past the rule on every call.
#[tokio::test]
async fn a_confirmed_admin_session_makes_sensitive_changes() {
    let (_addr, root, dir) = served("recent-admin-fresh", FILE).await;
    root.user_add(user("bob", Role::Consumer)).await.unwrap();
    age(dir.as_ref(), "root").await;
    root.confirm_password("correct horse".into()).await.unwrap();

    for (call, outcome) in sensitive(&root).await {
        assert_ne!(outcome, Some(error_code::RECENT_SIGN_IN_REQUIRED), "{call}");
        // Nothing else stands in their way here: each is made.
        if call.contains("(network.") || call.contains("(http_playback.") {
            assert_eq!(outcome, None, "{call}");
        }
    }
    let users = root.user_list().await.unwrap();
    assert!(
        users
            .iter()
            .any(|u| u.username == "carol" && u.role == Role::Admin)
    );
}
