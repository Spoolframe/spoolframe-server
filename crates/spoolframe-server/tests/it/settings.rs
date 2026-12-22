//! Settings changed at run time through the admin API (P3-10): checked as
//! a file is, saved in the runtime layer, applied at once or flagged for
//! a restart.

use std::net::SocketAddr;
use std::sync::Arc;

use jsonrpsee::ws_client::WsClient;
use serde_json::json;
use spoolframe_admin_api::{
    AdminActionKind, AdminApiClient, CustomField, FieldWidget, MeApiClient, RestartMode,
    SchemaField, SchemaPage, SchemaPlace, SettingApply, SettingArea, SettingBounds, SettingLayer,
    error_code,
};
use spoolframe_server::admin::{
    self, Admin, CookiePolicy, Origins, SetupCode, TrustedProxies, Wizard,
};
use spoolframe_server::auth::Auth;
use spoolframe_server::catalog::LiveCatalog;
use spoolframe_server::config::ServerConfig;
use spoolframe_server::config::WatchSyncConfig;
use spoolframe_server::config::layers::{Layers, Locations};
use spoolframe_server::plex_accounts::{PlexAccounts, configured_owner};
use spoolframe_server::plex_sync::WatchSync;
use spoolframe_server::runtime::{Live, RuntimeSettings};
use spoolframe_server::store::Store;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::admin::{CODE, admin, anonymous, code, setup, state_dir, with_token};

/// The admin API with runtime settings over the provided file `file`, and
/// its first admin.
pub(crate) async fn served(
    test: &str,
    file: &str,
) -> (SocketAddr, WsClient, spoolframe_test_dir::TestDir) {
    let (addr, dir) = served_with(test, file, Wizard::default()).await;
    let token = anonymous(addr)
        .await
        .setup(setup(CODE, "root", "correct horse"))
        .await
        .unwrap()
        .token;
    (addr, with_token(addr, &token).await, dir)
}

/// The admin API with runtime settings over `file` in a new state
/// directory, its wizard reaching `wizard`; nobody set up yet.
pub(crate) async fn served_with(
    test: &str,
    file: &str,
    wizard: Wizard,
) -> (SocketAddr, spoolframe_test_dir::TestDir) {
    let dir = state_dir(test).await;
    let addr = serve_in(dir.as_ref(), file, wizard).await;
    (addr, dir)
}

/// The admin API over the state in `dir`, as a server (re)started there.
pub(crate) async fn serve_in(dir: &std::path::Path, file: &str, wizard: Wizard) -> SocketAddr {
    serve_syncing(dir, file, wizard, false).await.0
}

/// [`serve_in`], with its store and Plex watch sync, whose scheduled runs
/// are started only with `start`: otherwise runs are only the ones a test
/// asks for.
pub(crate) async fn serve_syncing(
    dir: &std::path::Path,
    file: &str,
    wizard: Wizard,
    start: bool,
) -> (SocketAddr, Store) {
    serve_syncing_with(dir, file, wizard, start, false).await
}

/// [`serve_syncing`], and with `library` the Plex catalog's watch state
/// and playlists for the methods that read them (PX-40).
pub(crate) async fn serve_syncing_with(
    dir: &std::path::Path,
    file: &str,
    wizard: Wizard,
    start: bool,
    library: bool,
) -> (SocketAddr, Store) {
    let (addr, store, _, _) = serve_parts(dir, file, wizard, start, library).await;
    (addr, store)
}

/// [`served`], with the catalog it serves and who sees each source: for
/// a test that watches what the catalog serves as the admin API changes
/// it.
pub(crate) async fn served_watching(
    test: &str,
    file: &str,
) -> (
    WsClient,
    spoolframe_test_dir::TestDir,
    Arc<LiveCatalog>,
    Arc<spoolframe_server::sharing::Sharing>,
) {
    let dir = state_dir(test).await;
    let (addr, _, catalog, sharing) =
        serve_parts(dir.as_ref(), file, Wizard::default(), false, false).await;
    let token = anonymous(addr)
        .await
        .setup(setup(CODE, "root", "correct horse"))
        .await
        .unwrap()
        .token;
    (with_token(addr, &token).await, dir, catalog, sharing)
}

async fn serve_parts(
    dir: &std::path::Path,
    file: &str,
    wizard: Wizard,
    start: bool,
    library: bool,
) -> (
    SocketAddr,
    Store,
    Arc<LiveCatalog>,
    Arc<spoolframe_server::sharing::Sharing>,
) {
    let file_path = dir.join("server.ucl");
    std::fs::write(&file_path, file).unwrap();
    let layers = Layers::load(&Locations {
        state_dir: dir.to_owned(),
        config: Some(file_path),
    })
    .unwrap();
    let secrets = spoolframe_server::config::secrets::Secrets::new(dir);
    let plex = spoolframe_server::runtime::plex_catalog(
        &layers.config().unwrap(),
        &layers,
        &secrets,
        &spoolframe_plex::Changes::new(),
    )
    .await
    .unwrap()
    .map(Arc::new);
    let catalog = Arc::new(LiveCatalog::new(plex));
    let cookies = CookiePolicy::default();
    let settings = RuntimeSettings::new(
        layers,
        dir,
        Live {
            catalog: catalog.clone(),
            cookies: cookies.clone(),
            ..Live::default()
        },
        spoolframe_admin_api::RestartMode::InPlace,
    );
    let auth = Auth::new(Store::open(dir).await.unwrap());
    let owner = configured_owner(&settings.layers().config().unwrap(), auth.store())
        .await
        .unwrap();
    let config = settings.layers().config().unwrap();
    let accounts = Arc::new(PlexAccounts::new(
        secrets,
        auth.store().clone(),
        wizard.plex_site(),
        owner,
    ));
    let sync = Arc::new(WatchSync::new(
        catalog.clone(),
        accounts.clone(),
        config.watch.rules().unwrap().started_after,
        config
            .plex
            .as_ref()
            .map_or(WatchSyncConfig::DEFAULT_INTERVAL, |p| p.sync_interval()),
    ));
    if start {
        // Nothing saves watch state through `Watch` here: no changes.
        let (never, changes) = tokio::sync::broadcast::channel(1);
        sync.start(changes);
        // Closed, the runs would stop after the first.
        std::mem::forget(never);
    }
    let store = auth.store().clone();
    // Watch state, as a server has it: what a library sorted and
    // filtered as clients ask it is read through.
    let watch = Arc::new(spoolframe_server::watch::Watch::new(
        store.clone(),
        catalog.clone(),
        // Nothing these tests call probes a file.
        Arc::new(spoolframe_media::Prober::new(
            spoolframe_media::sandbox::Tool::unconfined("ffprobe"),
            spoolframe_media::Prober::DEFAULT_TIMEOUT,
        )),
        spoolframe_server::watch::WatchRules::default(),
    ));
    // Who each source is shared with (P9-12), rows following the catalog.
    let sharing = spoolframe_server::sharing::Sharing::load(store.clone(), Some(catalog.clone()))
        .await
        .unwrap();
    tokio::spawn(sharing.clone().follow_catalog());
    let library = library.then(|| {
        let catalog: Arc<dyn spoolframe_catalog::Catalog> = catalog.clone();
        let watch = watch.clone();
        spoolframe_server::mcp::Library {
            playlists: Arc::new(
                spoolframe_server::playlists::Playlists::new(
                    store.clone(),
                    catalog.clone(),
                    watch.clone(),
                )
                .with_covers(Arc::new(spoolframe_server::covers::Covers::new(
                    dir,
                    spoolframe_media::sandbox::Tool::unconfined("ffmpeg"),
                ))),
            ),
            catalog,
            watch,
            sharing: sharing.clone(),
        }
    });
    let kept = (catalog.clone(), sharing.clone());
    let (addr, handle) = admin::serve(
        "127.0.0.1:0".parse().unwrap(),
        Admin {
            library,
            sharing: Some(sharing),
            plex: catalog,
            cookies,
            settings: Some(Arc::new(settings)),
            accounts: Some(accounts),
            plex_sync: Some(sync),
            watch: Some(watch),
            wizard,
            // Cheap keys: a test's backup opens like any other.
            backups: Some(Arc::new(
                spoolframe_server::backup::Backups::new(
                    dir,
                    spoolframe_server::backup::KdfParams::TEST,
                )
                .unwrap(),
            )),
            ..admin(auth, Some(SetupCode::new(CODE)))
        },
        Origins::default(),
        TrustedProxies::default(),
    )
    .await
    .unwrap();
    std::mem::forget(handle);
    (addr, store, kept.0, kept.1)
}

/// A PMS with one movie, whose file Plex has at `/data/movies/a.mkv`.
pub(crate) async fn pms() -> MockServer {
    let pms = MockServer::start().await;
    let json = |body: serde_json::Value| ResponseTemplate::new(200).set_body_json(body);
    Mock::given(method("GET"))
        .and(path("/library/sections"))
        .respond_with(json(json!({ "MediaContainer": { "Directory": [
            { "key": "1", "type": "movie", "title": "Movies",
              "Location": [{ "path": "/data/movies" }] },
        ] } })))
        .mount(&pms)
        .await;
    Mock::given(method("GET"))
        .and(path("/library/sections/1/all"))
        .respond_with(json(
            json!({ "MediaContainer": { "totalSize": 1, "Metadata": [
            { "ratingKey": "10", "type": "movie", "title": "A",
              "Media": [{ "Part": [{ "file": "/data/movies/a.mkv" }] }] },
        ] } }),
        ))
        .mount(&pms)
        .await;
    pms
}

#[tokio::test]
async fn a_path_mapping_set_at_run_time_is_used_at_once() {
    let pms = pms().await;
    let (_addr, root, dir) = served(
        "live-mapping",
        &format!(r#"plex {{ url = "{}"; }}"#, pms.uri()),
    )
    .await;
    let media = dir.as_ref().join("media");
    std::fs::create_dir_all(&media).unwrap();
    std::fs::write(media.join("a.mkv"), b"movie").unwrap();

    let before = root.plex_check_paths(None).await.unwrap().reports;
    assert_eq!((before[0].ok, before[0].no_mapping.count), (0, 1));

    let entry = root
        .setting_set(
            "plex.path_mapping".into(),
            json!([{ "from": "/data/movies", "to": media }]),
        )
        .await
        .unwrap();
    assert_eq!(entry.apply, SettingApply::Live);
    assert!(!entry.restart_pending);
    assert_eq!(entry.layer, Some(SettingLayer::Runtime));
    let after = root.plex_check_paths(None).await.unwrap().reports;
    assert_eq!((after[0].ok, after[0].no_mapping.count), (1, 0));
    let saved = std::fs::read_to_string(dir.as_ref().join("runtime.ucl")).unwrap();
    assert!(saved.contains("/data/movies"), "{saved}");
}

/// The web UI's "Every library" row (P3-18): a mapping with no library
/// goes as the admin API's type serializes it, `"library": null`.
#[tokio::test]
async fn a_mapping_for_every_library_is_saved_as_the_web_ui_sends_it() {
    let pms = pms().await;
    let (_addr, root, dir) = served(
        "every-library-mapping",
        &format!(r#"plex {{ url = "{}"; }}"#, pms.uri()),
    )
    .await;
    let media = dir.as_ref().join("media");
    std::fs::create_dir_all(&media).unwrap();
    std::fs::write(media.join("a.mkv"), b"movie").unwrap();
    let mapping = spoolframe_admin_api::PathMappingEntry {
        library: None,
        from: "/data/movies".into(),
        to: media.display().to_string(),
    };
    root.setting_set(
        "plex.path_mapping".into(),
        serde_json::to_value(vec![mapping]).unwrap(),
    )
    .await
    .unwrap();
    let after = root.plex_check_paths(None).await.unwrap().reports;
    assert_eq!((after[0].ok, after[0].no_mapping.count), (1, 0));
}

#[tokio::test]
async fn the_last_check_of_every_file_is_kept_with_its_time_until_the_mappings_change() {
    let pms = pms().await;
    let (_addr, root, dir) = served(
        "last-path-check",
        &format!(r#"plex {{ url = "{}"; }}"#, pms.uri()),
    )
    .await;
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    };
    assert_eq!(root.plex_last_path_check().await.unwrap(), None);

    let started = now();
    let run = root.plex_check_paths(None).await.unwrap();
    assert!(
        (started..=now()).contains(&run.at),
        "{} not in {started}..",
        run.at
    );
    assert_eq!(run.reports[0].library, "Movies");
    assert_eq!(root.plex_last_path_check().await.unwrap(), Some(run));

    // A mapping changed: the check said what the old one found.
    let media = dir.as_ref().join("media");
    root.setting_set(
        "plex.path_mapping".into(),
        json!([{ "from": "/data/movies", "to": media }]),
    )
    .await
    .unwrap();
    assert_eq!(root.plex_last_path_check().await.unwrap(), None);
}

#[tokio::test]
async fn a_restart_setting_is_saved_and_flagged() {
    let (_addr, root, _dir) = served("restart-setting", "").await;
    let entry = root
        .setting_set("admin.listen".into(), json!("127.0.0.1:7499"))
        .await
        .unwrap();
    assert_eq!(entry.apply, SettingApply::Restart);
    assert!(entry.restart_pending);
    let all = root.settings().await.unwrap();
    let listed = all
        .entries
        .iter()
        .find(|e| e.key == "admin.listen")
        .unwrap();
    assert!(listed.restart_pending);
}

/// The wizard's Playback step saves "Optimized versions" (PX-37) with
/// `setting_set`: off until it is saved on, kept in the runtime layer, and
/// applied at the next start.
#[tokio::test]
async fn binge_ahead_is_off_then_saved_on_through_the_wizard_s_method() {
    let (_addr, root, dir) = served("optimized-setting", "").await;
    let all = root.settings().await.unwrap();
    let listed = |all: &spoolframe_admin_api::Settings, key: &str| {
        all.entries.iter().find(|e| e.key == key).cloned().unwrap()
    };
    assert_eq!(
        listed(&all, "optimized.binge_ahead").value,
        Some(json!(false)),
        "off by default"
    );
    for (key, value) in [
        ("optimized.binge_ahead", json!(true)),
        ("optimized.max_size_mb", json!(16384)),
    ] {
        let entry = root.setting_set(key.into(), value).await.unwrap();
        assert_eq!(entry.apply, SettingApply::Restart, "{key}");
    }
    let all = root.settings().await.unwrap();
    let enabled = listed(&all, "optimized.binge_ahead");
    assert_eq!(
        (enabled.value, enabled.layer, enabled.restart_pending),
        (Some(json!(true)), Some(SettingLayer::Runtime), true)
    );
    assert_eq!(
        listed(&all, "optimized.max_size_mb").value,
        Some(json!(16384))
    );
    // And it is what a start reads back from the runtime layer.
    let layers = Layers::load(&Locations {
        state_dir: dir.as_ref().to_owned(),
        config: Some(dir.as_ref().join("server.ucl")),
    })
    .unwrap();
    let config = layers.config().unwrap();
    assert!(config.optimized.binge_ahead());
    let pool = config.optimized.place(dir.as_ref()).unwrap();
    assert_eq!(pool.max_size_bytes, 16384 << 20);
}

/// The directory of the copies may not be the state directory, nor hold
/// it: the media sandbox would refuse to start.
#[tokio::test]
async fn optimized_versions_in_the_state_dir_or_above_it_are_refused() {
    let (_addr, root, dir) = served("optimized-setting-dir", "").await;
    root.setting_set("optimized.binge_ahead".into(), json!(true))
        .await
        .unwrap();
    let state = dir.as_ref().to_str().unwrap().to_owned();
    let above = dir.as_ref().parent().unwrap().to_str().unwrap().to_owned();
    for bad in [state, above] {
        match root
            .setting_set("optimized.dir".into(), json!(bad))
            .await
            .unwrap_err()
        {
            jsonrpsee::core::ClientError::Call(e) => {
                assert_eq!(e.code(), error_code::INVALID_INPUT, "{bad}");
                assert!(e.message().contains("optimized.dir"), "{}", e.message());
            }
            other => panic!("{other}"),
        }
    }
    root.setting_set("optimized.dir".into(), json!("/srv/copies"))
        .await
        .unwrap();
}

/// Without a supervisor the server starts itself again in place, so a
/// restart is offered, and said to be done that way.
#[tokio::test]
async fn an_unsupervised_server_offers_a_restart_in_place() {
    let (_addr, root, _dir) = served("restart-in-place", "").await;
    let all = root.settings().await.unwrap();
    assert!(all.can_restart);
    assert_eq!(all.restart_mode, RestartMode::InPlace);
    root.restart().await.unwrap();
}

#[tokio::test]
async fn an_invalid_value_is_refused_with_the_message_a_file_would_get() {
    let (_addr, root, _dir) = served("invalid-setting", "").await;
    let file = ServerConfig::parse(&format!(
        "schema = {:?}; watch {{ watched_percent = 0; }}",
        ServerConfig::SCHEMA
    ))
    .unwrap_err()
    .to_string();
    match root
        .setting_set("watch.watched_percent".into(), json!(0))
        .await
        .unwrap_err()
    {
        jsonrpsee::core::ClientError::Call(e) => {
            assert_eq!(e.code(), error_code::INVALID_INPUT);
            assert_eq!(e.message(), file);
        }
        other => panic!("{other}"),
    }
    let unknown = root
        .setting_set("plex.urll".into(), json!("http://nas:32400"))
        .await
        .unwrap_err();
    assert_eq!(code(unknown), error_code::INVALID_INPUT);
}

#[tokio::test]
async fn a_locked_file_s_keys_are_shown_locked_and_refused() {
    let (_addr, root, _dir) = served("locked-setting", r#"locked = true; name = "Nimble";"#).await;
    let all = root.settings().await.unwrap();
    let name = all.entries.iter().find(|e| e.key == "name").unwrap();
    assert!(name.locked);
    assert_eq!(name.layer, Some(SettingLayer::File));
    assert!(all.config_file.is_some());
    let refused = root
        .setting_set("name".into(), json!("Den"))
        .await
        .unwrap_err();
    assert_eq!(code(refused), error_code::SETTING_LOCKED);
    // What the file leaves out is not locked.
    let port = all
        .entries
        .iter()
        .find(|e| e.key == "network.port")
        .unwrap();
    assert!(!port.locked);
}

#[tokio::test]
async fn plex_set_up_at_run_time_answers_at_once() {
    let pms = pms().await;
    let (_addr, root, _dir) = served("plex-at-run-time", "").await;
    assert_eq!(
        code(root.plex_check_paths(None).await.unwrap_err()),
        error_code::NOT_CONFIGURED
    );
    root.setting_set("plex.url".into(), json!(pms.uri()))
        .await
        .unwrap();
    let reports = root.plex_check_paths(None).await.unwrap().reports;
    assert_eq!(reports[0].library, "Movies");
}

#[tokio::test]
async fn a_consumer_cannot_see_or_change_settings() {
    let (addr, root, _dir) = served("settings-forbidden", "").await;
    root.user_add(spoolframe_admin_api::NewUser {
        username: "alice".into(),
        display_name: None,
        password: "battery staple".into(),
        role: spoolframe_admin_api::Role::Consumer,
    })
    .await
    .unwrap();
    let login = anonymous(addr)
        .await
        .login(crate::admin::creds("alice", "battery staple"))
        .await
        .unwrap();
    let alice = with_token(addr, &login.token).await;
    assert_eq!(
        code(alice.settings().await.unwrap_err()),
        error_code::FORBIDDEN
    );
    assert_eq!(
        code(
            alice
                .setting_set("name".into(), json!("Mine"))
                .await
                .unwrap_err()
        ),
        error_code::FORBIDDEN
    );
    assert_eq!(
        code(alice.settings_index().await.unwrap_err()),
        error_code::FORBIDDEN
    );
    assert_eq!(
        code(alice.settings_schema().await.unwrap_err()),
        error_code::FORBIDDEN
    );
    assert_eq!(
        code(alice.admin_actions().await.unwrap_err()),
        error_code::FORBIDDEN
    );
    assert_eq!(
        code(alice.catalog_search("alien".into(), 10).await.unwrap_err()),
        error_code::FORBIDDEN
    );
}

/// Each setting comes with its built-in default, so the web says "default
/// 20 GiB" beside a changed value rather than typing it into help; a
/// setting the server does without has none, and so has a secret.
#[tokio::test]
async fn each_setting_says_its_default() {
    let (_addr, root, _dir) = served("settings-defaults", "").await;
    root.setting_set("transcode.scratch_limit_mb".into(), json!(40960))
        .await
        .unwrap();
    let all = root.settings().await.unwrap();
    let entry = |key: &str| all.entries.iter().find(|e| e.key == key).unwrap().clone();
    let scratch = entry("transcode.scratch_limit_mb");
    assert_eq!(scratch.value, Some(json!(40960)));
    assert_eq!(scratch.default, Some(json!(20480)));
    assert_eq!(entry("name").default, Some(json!("Spoolframe")));
    assert_eq!(entry("network.mdns").default, Some(json!(true)));
    assert_eq!(entry("plex.url").default, None);
    assert_eq!(entry("plex.token").default, None);

    // Reset to default is settingUnset: the default is the value again.
    let reset = root
        .setting_unset("transcode.scratch_limit_mb".into())
        .await
        .unwrap();
    assert_eq!(reset.value, reset.default);
    assert_eq!(reset.layer, Some(SettingLayer::Default));
}

/// The actions search and commands offers are the admin API's own:
/// restart asks first and needs a recent sign-in, and says how many
/// changes wait for it; finding subtitles needs an item.
#[tokio::test]
async fn the_actions_are_the_ones_the_api_has() {
    let (_addr, root, _dir) = served("admin-actions", "").await;
    let actions = root.admin_actions().await.unwrap();
    let kinds: Vec<_> = actions.iter().map(|a| a.kind).collect();
    assert_eq!(
        kinds,
        [
            AdminActionKind::AddSource,
            AdminActionKind::Invite,
            AdminActionKind::CheckPaths,
            AdminActionKind::Restart,
            AdminActionKind::FindSubtitles,
        ]
    );
    let restart = |all: &[spoolframe_admin_api::AdminAction]| {
        all.iter()
            .find(|a| a.kind == AdminActionKind::Restart)
            .unwrap()
            .clone()
    };
    let before = restart(&actions);
    assert!(before.confirm && before.recent_sign_in);
    assert_eq!(
        before.description,
        "Connected devices drop for a few seconds"
    );
    root.setting_set("admin.listen".into(), json!("127.0.0.1:7499"))
        .await
        .unwrap();
    let after = restart(&root.admin_actions().await.unwrap());
    assert_eq!(after.description, "Applies 1 change waiting for a restart");
    assert!(
        actions
            .iter()
            .find(|a| a.kind == AdminActionKind::FindSubtitles)
            .unwrap()
            .needs_item
    );
}

/// The settings index names every setting `settings` lists, in its
/// order, each with a label, help, an area and the anchor of its field.
#[tokio::test]
async fn the_settings_index_describes_every_setting() {
    let (_addr, root, _dir) = served("settings-index", "").await;
    let all = root.settings().await.unwrap();
    let index = root.settings_index().await.unwrap();
    assert_eq!(
        index.iter().map(|i| i.key.as_str()).collect::<Vec<_>>(),
        all.entries
            .iter()
            .map(|e| e.key.as_str())
            .collect::<Vec<_>>()
    );
    let port = index.iter().find(|i| i.key == "network.port").unwrap();
    assert_eq!(port.label, "App port");
    assert_eq!(port.area, SettingArea::Network);
    assert_eq!(port.anchor, "setting-network-port");
    assert!(!port.advanced);
    let announce = index
        .iter()
        .find(|i| i.key == "network.announce.add")
        .unwrap();
    assert!(announce.advanced);
    let limits = index
        .iter()
        .filter(|i| i.area == SettingArea::Federation)
        .count();
    // The switch and its 18 limits.
    assert_eq!(limits, 19);
}

/// The settings schema draws every setting `settings` lists, once with
/// its anchor, on its own area's page (the Ahead of time page draws some
/// again, without); a number with the bounds the
/// server takes, a choice with its options, a Sensitive setting with
/// what saving it does and the recent sign-in it needs.
#[tokio::test]
async fn the_settings_schema_draws_every_setting_once() {
    let (_addr, root, _dir) = served("settings-schema", "").await;
    let all = root.settings().await.unwrap();
    let schema = root.settings_schema().await.unwrap();
    let fields: Vec<(&SchemaPage, &SchemaField)> = schema
        .pages
        .iter()
        .flat_map(|p| {
            p.sections
                .iter()
                .flat_map(move |s| s.fields.iter().map(move |f| (p, f)))
        })
        .collect();
    let mut anchored: Vec<&str> = fields
        .iter()
        .filter(|(_, f)| f.anchor.is_some())
        .map(|(_, f)| f.key.as_str())
        .collect();
    anchored.sort();
    let mut keys: Vec<&str> = all.entries.iter().map(|e| e.key.as_str()).collect();
    keys.sort();
    assert_eq!(anchored, keys);
    let index = root.settings_index().await.unwrap();
    // Each anchored place is on its own area's page; the Ahead of time
    // page only gathers second places.
    for (page, field) in &fields {
        let indexed = index.iter().find(|i| i.key == field.key).unwrap();
        if page.area == SettingArea::Ahead {
            assert_eq!(field.anchor, None, "{}", field.key);
            continue;
        }
        assert_eq!(page.area, indexed.area, "{}", field.key);
    }

    let field = |key: &str| fields.iter().find(|(_, f)| f.key == key).unwrap().1;
    let share = field("network.uplink.owner_share_percent");
    assert_eq!(share.widget, FieldWidget::Number);
    assert_eq!(share.unit, "%");
    assert_eq!(
        share.bounds,
        Some(SettingBounds {
            min: 0,
            max: Some(100)
        })
    );
    let tone = field("transcode.tone_map");
    assert_eq!(tone.widget, FieldWidget::Choice);
    assert_eq!(
        tone.options
            .iter()
            .map(|o| o.value.as_str())
            .collect::<Vec<_>>(),
        ["auto", "cpu", "gpu", "libplacebo"]
    );
    let public = field("admin.public_url");
    assert!(public.risk.as_deref().unwrap().contains("passkeys"));
    assert!(public.recent_sign_in);
    let name = field("name");
    assert_eq!((name.risk.as_deref(), name.recent_sign_in), (None, false));
    // `network.wan`'s Sensitive switch is its second place: no anchor.
    let switch = fields
        .iter()
        .find(|(_, f)| f.custom == Some(CustomField::WanSwitch))
        .unwrap()
        .1;
    assert_eq!(
        (switch.key.as_str(), switch.anchor.as_ref()),
        ("network.wan", None)
    );
    let federation = schema
        .pages
        .iter()
        .find(|p| p.slug == "federation")
        .unwrap();
    assert_eq!(federation.place, SchemaPlace::Federation);
}

/// The `Set-Cookie` of a password sign-in from the listener's own page.
async fn sign_in_cookie(addr: SocketAddr) -> String {
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/auth/login"))
        .header("origin", format!("http://{addr}"))
        .json(&json!({ "username": "root", "password": "correct horse" }))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{response:?}");
    response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn insecure_cookies_turned_on_apply_to_the_next_sign_in() {
    let (addr, root, _dir) = served("insecure-cookies", "").await;
    assert!(sign_in_cookie(addr).await.contains("Secure"));
    root.setting_set("admin.insecure_cookies".into(), json!(true))
        .await
        .unwrap();
    let cookie = sign_in_cookie(addr).await;
    assert!(
        !cookie.contains("Secure") && cookie.contains("HttpOnly"),
        "{cookie}"
    );
    let site: serde_json::Value = reqwest::get(format!("http://{addr}/auth/site"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(site["insecureCookies"], true);
}

/// Behind an HTTPS proxy, insecure cookies only downgrade the cookie
/// (PX-11 finding 32): refused, whichever of the two settings comes
/// second, and nothing is saved.
#[tokio::test]
async fn insecure_cookies_are_refused_behind_an_https_public_url() {
    let (_addr, root, dir) = served(
        "insecure-cookies-https",
        r#"admin { public_url = "https://media.example.org"; }"#,
    )
    .await;
    let refused = root
        .setting_set("admin.insecure_cookies".into(), json!(true))
        .await
        .unwrap_err();
    assert_eq!(code(refused), error_code::INVALID_INPUT);
    assert!(!dir.as_ref().join("runtime.ucl").exists());

    let (_addr, root, _dir) = served("insecure-cookies-then-https", "").await;
    root.setting_set("admin.insecure_cookies".into(), json!(true))
        .await
        .unwrap();
    let refused = root
        .setting_set(
            "admin.public_url".into(),
            json!("https://media.example.org"),
        )
        .await
        .unwrap_err();
    assert_eq!(code(refused), error_code::INVALID_INPUT);
    // Plain HTTP behind the proxy is what insecure cookies are for.
    root.setting_set("admin.public_url".into(), json!("http://10.0.0.6:7421"))
        .await
        .unwrap();
}

/// A change that would put an unnamed proxy in front of a loopback
/// listener is refused, so the server is never left unable to start
/// (PX-11 finding 38, the second review's M-4); naming the proxy first
/// lets it through.
#[tokio::test]
async fn a_public_url_on_a_loopback_listener_needs_its_proxy_named() {
    let (_addr, root, dir) = served(
        "unnamed-proxy-change",
        r#"admin { listen = "127.0.0.1:7421"; }"#,
    )
    .await;
    let refused = root
        .setting_set(
            "admin.public_url".into(),
            json!("https://media.example.org"),
        )
        .await
        .unwrap_err();
    assert_eq!(code(refused), error_code::INVALID_INPUT);
    assert!(!dir.as_ref().join("runtime.ucl").exists());

    root.setting_set("admin.trusted_proxies".into(), json!("127.0.0.1"))
        .await
        .unwrap();
    root.setting_set(
        "admin.public_url".into(),
        json!("https://media.example.org"),
    )
    .await
    .unwrap();
}

/// A sign-in provider's client secret set in the web UI (P3-04): kept as a
/// secret file, readable by the server's user only, and never shown; a
/// provider whose config names a file reads that file instead.
#[tokio::test]
async fn a_sign_in_provider_s_client_secret_is_kept_as_a_secret() {
    use std::os::unix::fs::PermissionsExt;
    let file = r#"
        admin { public_url = "https://media.example.org"; }
        auth { oidc [
            { name = "Pocket ID"; issuer = "https://id.example.org"; client_id = "spoolframe"; },
            { name = "Filed"; issuer = "https://other.example.org"; client_id = "x";
              client_secret_file = "/run/secrets/filed"; },
        ] }
    "#;
    let (_addr, root, dir) = served("sso-secret", file).await;
    root.sso_set_client_secret("Pocket ID".into(), Some(" s3cr3t-client \n".into()))
        .await
        .unwrap();
    let kept = dir.as_ref().join("secrets").join("oidc-pocket-id");
    assert_eq!(crate::support::read_secret(&kept), "s3cr3t-client");
    assert_eq!(
        std::fs::metadata(&kept).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let all = serde_json::to_string(&root.settings().await.unwrap()).unwrap();
    assert!(!all.contains("s3cr3t"), "{all}");
    assert!(all.contains("auth.oidc"), "{all}");

    let locked = root
        .sso_set_client_secret("Filed".into(), Some("x".into()))
        .await;
    assert_eq!(code(locked.unwrap_err()), error_code::SETTING_LOCKED);
    let unknown = root
        .sso_set_client_secret("Nobody".into(), Some("x".into()))
        .await;
    assert_eq!(code(unknown.unwrap_err()), error_code::NOT_CONFIGURED);
    root.sso_set_client_secret("Pocket ID".into(), None)
        .await
        .unwrap();
    assert!(!kept.exists());
}

/// A pasted client secret left by a provider's change (renamed, removed,
/// or reading its secret from a file) is deleted after the change is
/// saved: the web UI saves `auth.oidc` first, so a refused save never
/// costs the working secret. A secret a provider reads when the cleanup
/// comes, under any spelling of the name, is kept: another admin may
/// have made the provider again meanwhile. Clearing a provider's own
/// secret still works.
#[tokio::test]
async fn an_unused_pasted_secret_is_deleted_and_a_read_one_kept() {
    let file = r#"admin { public_url = "https://media.example.org"; }"#;
    let (_addr, root, dir) = served("sso-secret-after", file).await;
    let provider = |name: &str, extra: serde_json::Value| {
        let mut p =
            json!({ "name": name, "issuer": "https://id.example.org", "client_id": "spoolframe" });
        if let (Some(p), Some(extra)) = (p.as_object_mut(), extra.as_object()) {
            p.extend(extra.clone());
        }
        p
    };
    let secrets = dir.as_ref().join("secrets");
    let pocket = secrets.join("oidc-pocket-id");
    let kanidm = secrets.join("oidc-kanidm");
    let set = |list: serde_json::Value| root.setting_set("auth.oidc".into(), list);

    // Renamed: the old name's secret goes once the rename is saved.
    set(json!([provider("Pocket ID", json!({}))]))
        .await
        .unwrap();
    root.sso_set_client_secret("Pocket ID".into(), Some("s3cret".into()))
        .await
        .unwrap();
    set(json!([provider("Kanidm", json!({}))])).await.unwrap();
    assert!(
        root.sso_forget_unused_client_secret("Pocket ID".into())
            .await
            .unwrap()
    );
    assert!(!pocket.exists());
    // Setting or clearing one still needs a provider that reads it.
    let gone = root
        .sso_set_client_secret("Pocket ID".into(), Some("x".into()))
        .await;
    assert_eq!(code(gone.unwrap_err()), error_code::NOT_CONFIGURED);
    let gone = root.sso_set_client_secret("Pocket ID".into(), None).await;
    assert_eq!(code(gone.unwrap_err()), error_code::NOT_CONFIGURED);

    // Given a file: its pasted secret goes too.
    root.sso_set_client_secret("Kanidm".into(), Some("s3cret".into()))
        .await
        .unwrap();
    set(json!([provider(
        "Kanidm",
        json!({ "client_secret_file": "/run/secrets/kanidm" })
    )]))
    .await
    .unwrap();
    assert!(
        root.sso_forget_unused_client_secret("Kanidm".into())
            .await
            .unwrap()
    );
    assert!(!kanidm.exists());

    // Removed by one admin, made again with a new secret by another
    // before the first one's cleanup comes: the new secret is kept.
    set(json!([provider("Pocket ID", json!({}))]))
        .await
        .unwrap();
    root.sso_set_client_secret("Pocket ID".into(), Some("old".into()))
        .await
        .unwrap();
    set(json!([])).await.unwrap();
    set(json!([provider("Pocket ID", json!({}))]))
        .await
        .unwrap();
    root.sso_set_client_secret("Pocket ID".into(), Some("new".into()))
        .await
        .unwrap();
    assert!(
        !root
            .sso_forget_unused_client_secret("Pocket ID".into())
            .await
            .unwrap()
    );
    assert_eq!(crate::support::read_secret(&pocket), "new");
    // Nor under another spelling of the name.
    assert!(
        !root
            .sso_forget_unused_client_secret("pocket-id".into())
            .await
            .unwrap()
    );
    assert!(pocket.exists());

    // A provider's own secret is still cleared on purpose.
    root.sso_set_client_secret("Pocket ID".into(), None)
        .await
        .unwrap();
    assert!(!pocket.exists());
}
