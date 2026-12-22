//! Server backup (RFC-012): what a backup holds, and making one through
//! the admin API, as the web UI does.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use jsonrpsee::ws_client::WsClient;
use spoolframe_admin_api::{AdminApiClient, KeySavedBy, MeApiClient, NewUser, Role, error_code};
use spoolframe_server::backup::{KdfParams, archive};
use spoolframe_server::config::secrets::Secrets;
use spoolframe_server::store::Store;
use spoolframe_server::{identity, sealing};
use zeroize::Zeroizing;

use crate::admin::{CODE, anonymous, code, creds, setup, with_token};
use crate::recent_admin::age;
use crate::settings::served_with;
use crate::support::{
    Running, admin_addr, cli, closed_port_url, config_with_state, ids, server_with, setup_code,
};

pub(crate) const PASSWORD: &str = "a long backup password";

/// A state directory as a server that ran for a while leaves it: what a
/// backup holds, and what it leaves out.
pub(crate) async fn lived_in(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    // The identity first, as a server's first start makes it: once a
    // user is there, no key is made beside them.
    identity::load_or_create(dir, &Default::default()).unwrap();
    identity::load_or_create_server_id(dir).unwrap();
    let store = Store::open(dir).await.unwrap();
    store
        .add_user("alice", None, "phc", Role::Admin)
        .await
        .unwrap();
    store.close().await;
    identity::load_or_create_at(dir, identity::RELAY_KEY_FILE, &Default::default()).unwrap();
    let write = |path: &str, bytes: &[u8]| {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    };
    write("runtime.ucl", b"watch { watched_percent = 85; }\n");
    // In the clear, as a server older than RFC-013 left it, and as
    // private as the server keeps its secrets.
    write("secrets/plex-token", b"plex-secret-token");
    let private = |path: &str, mode: u32| {
        std::fs::set_permissions(
            dir.join(path),
            std::os::unix::fs::PermissionsExt::from_mode(mode),
        )
        .unwrap();
    };
    private("secrets", 0o700);
    private("secrets/plex-token", 0o600);
    write("images/playlists/0a1b2c.jpg", b"an uploaded cover");
    // What the server makes again, or keeps outside a backup.
    write("cache/artwork/poster.jpg", b"cached");
    write("cache/previews/1.jpg", b"preview");
    write("subtitles/film.srt", b"1\n");
    write("optimized/film.mp4", b"copy");
    // As every pool since PX-37 leaves it: its `making`, which is how a
    // pool from before the ownership mark is known for the server's.
    std::fs::create_dir_all(dir.join("optimized/making")).unwrap();
    write("relay-acme/cert.pem", b"cert");
    write("server.ucl", b"the config file");
    write("spoolframe.db.pre-0012", b"an old copy");
}

/// A backup of `dir` at `out` under [`PASSWORD`], its key made with
/// `params`.
async fn backup_with(
    dir: &Path,
    out: &Path,
    params: KdfParams,
) -> Result<archive::Made, spoolframe_server::backup::BackupError> {
    archive::create(
        dir,
        archive::Secrets {
            keys: Default::default(),
            endpoint_id: None,
        },
        out,
        Zeroizing::new(PASSWORD.to_owned()),
        params,
    )
    .await
}

/// A backup of `dir`, made as the CLI makes one but with cheap keys.
pub(crate) async fn backup_of(dir: &Path, out: &Path) {
    backup_with(dir, out, KdfParams::TEST).await.unwrap();
}

/// A downloaded backup's `bytes` opened with `password`, in `dir`: they
/// are a whole backup that password opens.
fn opens(dir: &Path, bytes: &[u8], password: &str) {
    let file = dir.join("downloaded.zip");
    std::fs::write(&file, bytes).unwrap();
    let opened = dir.join("opened");
    std::fs::create_dir(&opened).unwrap();
    archive::open(&file, password.as_bytes(), &opened).unwrap();
}

/// The backup `file`, open to read, as the CLI opens it for a restore.
pub(crate) fn open(file: &Path) -> std::fs::File {
    std::fs::File::open(file).unwrap()
}

/// Whether something holds `dir`'s state lock now. Not by taking it,
/// which would make the lock file.
fn lock_held(dir: &Path) -> bool {
    let Ok(file) = std::fs::File::open(dir.join(".lock")) else {
        return false;
    };
    matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

/// Every file under `dir`, by its path there.
pub(crate) fn files_under(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_owned()];
    while let Some(at) = stack.pop() {
        for entry in std::fs::read_dir(&at).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                found.push(
                    path.strip_prefix(dir)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    }
    found.sort();
    found
}

#[tokio::test]
async fn a_backup_holds_the_state_and_no_caches_images_or_subtitles() {
    let tmp = spoolframe_test_dir::TestDir::new("spoolframe-backup-holds").await;
    let state = tmp.as_ref().join("state");
    lived_in(&state).await;
    let file = tmp.as_ref().join("backup.zip");
    backup_of(&state, &file).await;

    assert_eq!(
        archive::list(&file).unwrap(),
        ["README.txt", "backup.sealed"]
    );
    let opened = tmp.as_ref().join("opened");
    std::fs::create_dir(&opened).unwrap();
    let manifest = archive::open(&file, PASSWORD.as_bytes(), &opened).unwrap();
    assert_eq!(
        files_under(&opened),
        [
            "endpoint.key",
            "images/playlists/0a1b2c.jpg",
            "relay.key",
            "runtime.ucl",
            "secrets/plex-token",
            "server.id",
            "spoolframe.db",
        ]
    );
    let mut named: Vec<&str> = manifest.files.iter().map(|f| f.path.as_str()).collect();
    named.sort_unstable();
    assert_eq!(named, files_under(&opened));
    assert_eq!(
        std::fs::read(opened.join("secrets/plex-token")).unwrap(),
        b"plex-secret-token"
    );
    // The work it did is gone.
    assert!(
        std::fs::read_dir(state.join("cache/backups"))
            .unwrap()
            .next()
            .is_none()
    );
}

/// RFC-013: a backup holds the secrets unwrapped, under its password
/// alone, and never the master key: it would open nothing elsewhere.
#[tokio::test]
async fn a_backup_holds_the_secrets_unwrapped_and_no_master_key() {
    let tmp = spoolframe_test_dir::TestDir::new("spoolframe-backup-unwrapped").await;
    let state = tmp.as_ref().join("state");
    lived_in(&state).await;
    Secrets::new(&state)
        .set("subdl-key", "wrapped-token")
        .await
        .unwrap();
    sealing::prepare(&state, &sealing::Delivery::Absent).unwrap();
    let key = identity::load_or_create(&state, &Default::default()).unwrap();
    let file = tmp.as_ref().join("backup.zip");
    backup_of(&state, &file).await;

    let opened = tmp.as_ref().join("opened");
    std::fs::create_dir(&opened).unwrap();
    archive::open(&file, PASSWORD.as_bytes(), &opened).unwrap();
    let files = files_under(&opened);
    assert!(!files.iter().any(|f| f.contains("master")), "{files:?}");
    assert_eq!(
        std::fs::read(opened.join("secrets/subdl-key")).unwrap(),
        b"wrapped-token"
    );
    assert_eq!(
        std::fs::read(opened.join("secrets/plex-token")).unwrap(),
        b"plex-secret-token"
    );
    assert_eq!(
        std::fs::read(opened.join("endpoint.key")).unwrap(),
        key.to_bytes()
    );
    assert_eq!(std::fs::read(opened.join("relay.key")).unwrap().len(), 32);
}

/// Without the password nothing about the server is readable: not a
/// file's name, a key or a setting.
#[tokio::test]
async fn nothing_in_a_backup_reads_without_its_password() {
    let tmp = spoolframe_test_dir::TestDir::new("spoolframe-backup-clear").await;
    let state = tmp.as_ref().join("state");
    lived_in(&state).await;
    let file = tmp.as_ref().join("backup.zip");
    backup_of(&state, &file).await;
    let bytes = std::fs::read(&file).unwrap();
    // The key itself, not its wrapped file.
    let key = identity::load_or_create(&state, &Default::default())
        .unwrap()
        .to_bytes();
    for needle in [
        b"plex-secret-token".as_slice(),
        b"secrets/plex-token",
        b"watched_percent",
        b"spoolframe.db",
        b"alice",
        &key,
    ] {
        assert!(
            !bytes.windows(needle.len()).any(|w| w == needle),
            "{:?}",
            String::from_utf8_lossy(needle)
        );
    }
    let mode =
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&file).unwrap().permissions());
    assert_eq!(mode & 0o777, 0o600);
}

#[tokio::test]
async fn a_backup_is_never_written_over_a_file() {
    let tmp = spoolframe_test_dir::TestDir::new("spoolframe-backup-exists").await;
    let state = tmp.as_ref().join("state");
    lived_in(&state).await;
    let file = tmp.as_ref().join("backup.zip");
    std::fs::write(&file, b"keep me").unwrap();
    let made = backup_with(&state, &file, KdfParams::TEST).await;
    assert!(made.is_err());
    assert_eq!(std::fs::read(&file).unwrap(), b"keep me");
}

/// The backup's key is made before anything of the server's is read
/// out: settings that make no key fail before the database is copied
/// (here, before it is found missing).
#[tokio::test]
async fn a_backup_s_key_is_made_before_the_database_is_read() {
    use spoolframe_server::backup::sealed::SealError;
    let tmp = spoolframe_test_dir::TestDir::new("spoolframe-backup-key-first").await;
    let state = tmp.as_ref().join("state");
    std::fs::create_dir_all(&state).unwrap();
    identity::load_or_create(&state, &Default::default()).unwrap();
    let no_key = KdfParams {
        lanes: 0,
        ..KdfParams::TEST
    };
    let made = backup_with(&state, &tmp.as_ref().join("backup.zip"), no_key).await;
    assert!(
        matches!(
            made,
            Err(spoolframe_server::backup::BackupError::Sealed(
                SealError::Settings
            ))
        ),
        "{made:?}"
    );
    assert!(!state.join("cache").exists());
}

/// A cache directory that is a link elsewhere is written through, as the
/// server's user may, but what it leads to never has its mode changed.
#[tokio::test]
async fn a_backup_never_changes_the_mode_of_where_a_linked_cache_leads() {
    use std::os::unix::fs::PermissionsExt as _;
    let tmp = spoolframe_test_dir::TestDir::new("spoolframe-backup-cache-link").await;
    let state = tmp.as_ref().join("state");
    lived_in(&state).await;
    let elsewhere = tmp.as_ref().join("elsewhere");
    std::fs::rename(state.join("cache"), &elsewhere).unwrap();
    std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink(&elsewhere, state.join("cache")).unwrap();
    backup_of(&state, &tmp.as_ref().join("backup.zip")).await;
    let mode = std::fs::metadata(&elsewhere).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
}

/// A backup cut off by a crash leaves the database in the clear in the
/// caches: the server removes it when it starts.
#[tokio::test]
async fn the_server_removes_a_cut_off_backup_s_work_at_start() {
    let tmp = spoolframe_test_dir::TestDir::new("spoolframe-backup-stale-work").await;
    let state = tmp.as_ref().join("state");
    lived_in(&state).await;
    let left = state.join("cache/backups/work-1234");
    std::fs::create_dir_all(&left).unwrap();
    std::fs::write(left.join("spoolframe.db"), b"password hashes").unwrap();
    spoolframe_server::backup::Backups::new(&state, KdfParams::TEST).unwrap();
    assert!(!left.exists());
    assert!(state.join("cache/artwork/poster.jpg").exists());
}

/// Settings whose key takes a moment, so a backup is still being made
/// when a test looks.
const SLOW: KdfParams = KdfParams {
    memory_kib: 16 * 1024,
    passes: 2,
    lanes: 1,
};

/// A web backup whose caller goes away keeps the one-at-a-time lock
/// until its files are written; and the backup it made, which nobody
/// will fetch, is removed when its time is up.
#[tokio::test]
async fn a_backup_whose_caller_went_away_holds_the_lock_and_is_removed_in_time() {
    use spoolframe_server::backup::{BackupError, Backups};
    let tmp = spoolframe_test_dir::TestDir::new("spoolframe-backup-cancelled").await;
    let state = tmp.as_ref().join("state");
    lived_in(&state).await;
    let backups = Backups::new(&state, SLOW)
        .unwrap()
        .ready_for(std::time::Duration::from_millis(300));
    let password = || Zeroizing::new(PASSWORD.to_owned());
    let cut = tokio::time::timeout(
        std::time::Duration::from_millis(20),
        backups.make("u", "den", password()),
    )
    .await;
    assert!(cut.is_err(), "made too fast to test: {cut:?}");
    assert!(matches!(
        backups.make("u", "den", password()).await,
        Err(BackupError::Busy)
    ));
    let waiting = state.join("cache/backups");
    let mut seen = false;
    for _ in 0..400 {
        let now = files_under(&waiting);
        seen |= !now.is_empty();
        if seen && now.is_empty() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("seen: {seen}, waiting: {:?}", files_under(&waiting));
}

/// A backup nobody fetched is removed at its time, with nothing else
/// asked of the server.
#[tokio::test]
async fn an_unfetched_backup_is_removed_when_its_time_is_up() {
    let tmp = spoolframe_test_dir::TestDir::new("spoolframe-backup-expiry").await;
    let state = tmp.as_ref().join("state");
    lived_in(&state).await;
    let backups = spoolframe_server::backup::Backups::new(&state, KdfParams::TEST)
        .unwrap()
        .ready_for(std::time::Duration::from_millis(200));
    backups
        .make("u", "den", Zeroizing::new(PASSWORD.to_owned()))
        .await
        .unwrap();
    let waiting = state.join("cache/backups");
    assert_eq!(files_under(&waiting).len(), 1);
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    assert!(files_under(&waiting).is_empty());
}

/// An admin API with a state directory and identity key, its first admin
/// `root` signed in: their client, and their token for HTTP.
async fn served_backups(
    test: &str,
) -> (SocketAddr, WsClient, String, spoolframe_test_dir::TestDir) {
    let (addr, dir) = served_with(test, "", Default::default()).await;
    identity::load_or_create(dir.as_ref(), &Default::default()).unwrap();
    let token = anonymous(addr)
        .await
        .setup(setup(CODE, "root", "correct horse"))
        .await
        .unwrap()
        .token;
    (addr, with_token(addr, &token).await, token, dir)
}

async fn download(addr: SocketAddr, path: &str, token: &str) -> reqwest::Response {
    reqwest::Client::new()
        .get(format!("http://{addr}{path}"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
}

/// Whether a whole download is recorded (its audit entry, written once
/// the last byte is out) within a few seconds.
async fn downloaded_soon(root: &WsClient) -> bool {
    for _ in 0..100 {
        let page = root.audit_list(0, 50).await.unwrap();
        if page.events.iter().any(|e| e.action == "backup.download") {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test]
async fn an_admin_makes_a_backup_and_downloads_it_once() {
    let (addr, root, token, dir) = served_backups("backup-download").await;
    let made = root.backup_create(Some(PASSWORD.into())).await.unwrap();
    assert!(made.password.is_none());
    assert!(made.file_name.starts_with("spoolframe-"), "{made:?}");

    let response = download(addr, &made.download, &token).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert!(
        response.headers()["content-disposition"]
            .to_str()
            .unwrap()
            .contains(&made.file_name)
    );
    let bytes = response.bytes().await.unwrap();
    assert_eq!(bytes.len() as u64, made.size);
    opens(dir.as_ref(), &bytes, PASSWORD);
    // Once: and nothing is left behind.
    assert_eq!(download(addr, &made.download, &token).await.status(), 404);
    assert!(files_under(&dir.as_ref().join("cache/backups")).is_empty());
    assert!(downloaded_soon(&root).await);
    let (audit, _) = root
        .audit_list(0, 10)
        .await
        .map(|p| (p.events, p.total))
        .unwrap();
    let actions: Vec<&str> = audit.iter().map(|e| e.action.as_str()).collect();
    assert!(actions.contains(&"backup.create"), "{actions:?}");
    assert!(actions.contains(&"backup.download"), "{actions:?}");
}

#[tokio::test]
async fn a_generated_password_is_returned_once_and_opens_the_backup() {
    let (addr, root, token, dir) = served_backups("backup-generated").await;
    let made = root.backup_create(None).await.unwrap();
    let password = made.password.expect("generated");
    let bytes = download(addr, &made.download, &token)
        .await
        .bytes()
        .await
        .unwrap();
    opens(dir.as_ref(), &bytes, &password);
}

/// The web's call gave up before the backup was made (its RPC times
/// out): the admin calling again gets the same backup and the same
/// generated password, until it is downloaded; then a call makes a new
/// one.
#[tokio::test]
async fn a_backup_made_for_a_call_that_gave_up_is_given_to_the_next() {
    let (addr, root, token, dir) = served_backups("backup-again").await;
    let first = root.backup_create(None).await.unwrap();
    let again = root.backup_create(None).await.unwrap();
    assert_eq!(again, first);
    let password = again.password.expect("generated");
    let bytes = download(addr, &again.download, &token)
        .await
        .bytes()
        .await
        .unwrap();
    opens(dir.as_ref(), &bytes, &password);
    let next = root.backup_create(None).await.unwrap();
    assert_ne!(next.download, first.download);
}

/// A call again while the backup is still being made waits for it,
/// rather than being refused as busy; one with another password is.
#[tokio::test]
async fn a_call_again_while_the_backup_is_made_waits_for_it() {
    use spoolframe_server::backup::{BackupError, Backups};
    let tmp = spoolframe_test_dir::TestDir::new("spoolframe-backup-join").await;
    let state = tmp.as_ref().join("state");
    lived_in(&state).await;
    let backups = Backups::new(&state, SLOW).unwrap();
    let given = || Some(Zeroizing::new(PASSWORD.to_owned()));
    let cut = tokio::time::timeout(
        std::time::Duration::from_millis(20),
        backups.make_or_join("u", "den", given()),
    )
    .await;
    assert!(cut.is_err(), "made too fast to test: {cut:?}");
    let other = Some(Zeroizing::new(format!("{PASSWORD} again")));
    assert!(matches!(
        backups.make_or_join("u", "den", other).await,
        Err(BackupError::Busy)
    ));
    let joined = backups.make_or_join("u", "den", given()).await.unwrap();
    assert!(joined.again && joined.generated.is_none(), "{joined:?}");
    assert!(
        backups
            .take(
                &joined.made.download[spoolframe_server::backup::ready::DOWNLOAD_PATH.len()..],
                "u"
            )
            .is_some()
    );
}

#[tokio::test]
async fn a_weak_password_is_refused() {
    let (_addr, root, _token, _dir) = served_backups("backup-weak").await;
    let err = root.backup_create(Some("short".into())).await.unwrap_err();
    assert_eq!(code(err), error_code::INVALID_INPUT);
}

#[tokio::test]
async fn a_non_admin_cannot_make_or_download_a_backup() {
    let (addr, root, _token, _dir) = served_backups("backup-consumer").await;
    root.user_add(NewUser {
        username: "bob".into(),
        display_name: None,
        password: "battery staple".into(),
        role: Role::Consumer,
    })
    .await
    .unwrap();
    let bob_token = anonymous(addr)
        .await
        .login(creds("bob", "battery staple"))
        .await
        .unwrap()
        .token;
    let bob = with_token(addr, &bob_token).await;
    let err = bob.backup_create(Some(PASSWORD.into())).await.unwrap_err();
    assert_eq!(code(err), error_code::FORBIDDEN);
    // Not someone else's either.
    let made = root.backup_create(Some(PASSWORD.into())).await.unwrap();
    assert_eq!(
        download(addr, &made.download, &bob_token).await.status(),
        403
    );
}

#[tokio::test]
async fn a_stale_sign_in_cannot_make_a_backup() {
    let (_addr, root, _token, dir) = served_backups("backup-stale").await;
    age(dir.as_ref(), "root").await;
    let err = root.backup_create(Some(PASSWORD.into())).await.unwrap_err();
    assert_eq!(code(err), error_code::RECENT_SIGN_IN_REQUIRED);
    root.confirm_password("correct horse".into()).await.unwrap();
    root.backup_create(Some(PASSWORD.into())).await.unwrap();
}

#[tokio::test]
async fn the_banner_shows_until_a_downloaded_backup_is_confirmed_saved() {
    let (addr, root, token, _dir) = served_backups("backup-banner").await;
    let nudge = root.backup_nudge().await.unwrap();
    assert!(nudge.show);
    assert_eq!(nudge.saved_at, None);
    let made = root.backup_create(Some(PASSWORD.into())).await.unwrap();
    // Made is not saved: only the download takes the file away, and
    // "I have the file" with no download counts nothing.
    assert!(root.backup_nudge().await.unwrap().show);
    assert_eq!(
        code(root.backup_saved().await.unwrap_err()),
        error_code::NO_SUCH_LINK
    );
    assert!(root.backup_nudge().await.unwrap().show);
    download(addr, &made.download, &token)
        .await
        .bytes()
        .await
        .unwrap();
    // Sent is not saved: the browser may not have kept the file (a Save
    // dialog cancelled), and the link works once.
    assert!(downloaded_soon(&root).await);
    assert!(root.backup_nudge().await.unwrap().show);
    root.backup_saved().await.unwrap();
    let nudge = root.backup_nudge().await.unwrap();
    assert!(!nudge.show);
    assert_eq!(nudge.saved_by, Some(KeySavedBy::Backup));
    let page = root.audit_list(0, 50).await.unwrap();
    assert!(page.events.iter().any(|e| e.action == "backup.saved"));
    // One download counts once.
    assert_eq!(
        code(root.backup_saved().await.unwrap_err()),
        error_code::NO_SUCH_LINK
    );
}

/// A HEAD would take the one download and send nothing: it is refused,
/// and the download is still there.
#[tokio::test]
async fn a_head_is_refused_and_leaves_the_download() {
    let (addr, root, token, _dir) = served_backups("backup-head").await;
    let made = root.backup_create(Some(PASSWORD.into())).await.unwrap();
    let head = reqwest::Client::new()
        .head(format!("http://{addr}{}", made.download))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), 405);
    assert_eq!(head.headers()["allow"], "GET");
    assert_eq!(download(addr, &made.download, &token).await.status(), 200);
}

/// The download holds every secret, as making it does: a sign-in older
/// than ten minutes is asked to confirm first, and the link still works
/// after.
#[tokio::test]
async fn a_stale_sign_in_cannot_download_a_backup() {
    let (addr, root, token, dir) = served_backups("backup-stale-download").await;
    let made = root.backup_create(Some(PASSWORD.into())).await.unwrap();
    age(dir.as_ref(), "root").await;
    assert_eq!(download(addr, &made.download, &token).await.status(), 403);
    root.confirm_password("correct horse".into()).await.unwrap();
    assert_eq!(download(addr, &made.download, &token).await.status(), 200);
}

/// A download is recorded once the whole file is sent, not when it
/// starts, and never counts the key saved: only the admin, who sees the
/// file, says that (`backupSaved`).
#[tokio::test]
async fn a_whole_download_is_recorded_and_does_not_count_the_key_saved() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let (addr, root, token, dir) = served_backups("backup-saved-at-end").await;
    // More than the connection's buffers hold, so the server waits on a
    // reader that does not read. Random, so it does not compress.
    let mut padding = vec![0u8; 8 << 20];
    blake3::Hasher::new().finalize_xof().fill(&mut padding);
    std::fs::create_dir_all(dir.as_ref().join("secrets")).unwrap();
    std::fs::write(dir.as_ref().join("secrets/padding"), padding).unwrap();
    let get = |path: &str| {
        format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\n\r\n")
    };
    // The headers of a download, read up to the body.
    async fn headers(conn: &mut tokio::net::TcpStream) -> String {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(conn.read_u8().await.unwrap());
        }
        String::from_utf8(head).unwrap()
    }

    // Stopped part way: not recorded.
    let made = root.backup_create(Some(PASSWORD.into())).await.unwrap();
    let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
    conn.write_all(get(&made.download).as_bytes())
        .await
        .unwrap();
    assert!(headers(&mut conn).await.starts_with("HTTP/1.1 200"));
    drop(conn);
    assert!(!downloaded_soon(&root).await);

    // Read to its end: recorded, and the banner stays.
    let made = root.backup_create(Some(PASSWORD.into())).await.unwrap();
    let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
    conn.write_all(get(&made.download).as_bytes())
        .await
        .unwrap();
    headers(&mut conn).await;
    let mut body = vec![0u8; usize::try_from(made.size).unwrap()];
    conn.read_exact(&mut body).await.unwrap();
    assert!(downloaded_soon(&root).await);
    assert!(root.backup_nudge().await.unwrap().show);
}

#[tokio::test]
async fn later_hides_the_banner_from_that_admin_only() {
    let (addr, root, _token, _dir) = served_backups("backup-later").await;
    root.user_add(NewUser {
        username: "carol".into(),
        display_name: None,
        password: "battery staple".into(),
        role: Role::Admin,
    })
    .await
    .unwrap();
    root.backup_nudge_later().await.unwrap();
    assert!(!root.backup_nudge().await.unwrap().show);
    let carol = anonymous(addr)
        .await
        .login(creds("carol", "battery staple"))
        .await
        .unwrap()
        .token;
    assert!(
        with_token(addr, &carol)
            .await
            .backup_nudge()
            .await
            .unwrap()
            .show
    );
}

/// The server binary as an operator runs it, on a config file
/// [`config_with_state`] wrote and the state directory beside it, not
/// made yet; its Plex is nowhere.
struct Binary {
    config: PathBuf,
    state: PathBuf,
}

/// A [`Binary`] in a directory of the test's own, which goes when the
/// first value is dropped.
async fn binary(test: &str) -> (spoolframe_test_dir::TestDir, Binary) {
    let (tmp, config) = config_with_state(test, &closed_port_url()).await;
    let state = config.with_file_name("state");
    (tmp, Binary { config, state })
}

impl Binary {
    /// Run `args` with `stdin`.
    fn run(&self, args: &[&str], stdin: &str) -> std::process::Output {
        cli(&self.config, args, stdin, &[])
    }

    /// What `id` prints: the endpoint id and the server id.
    fn id(&self) -> (String, String) {
        ids(&self.config)
    }
}

/// Back up, wipe the state, restore with the CLI: the server starts with
/// the same identity, users, settings, secrets and uploaded covers.
#[tokio::test]
async fn a_restored_backup_starts_as_the_same_server() {
    let (tmp, server) = binary("backup-roundtrip").await;
    lived_in(&server.state).await;
    let id = server.id();
    let file = tmp.as_ref().join("backup.zip");
    let relay_key =
        identity::load_or_create_at(&server.state, identity::RELAY_KEY_FILE, &Default::default())
            .unwrap()
            .public();
    let master_key = std::fs::read(server.state.join(sealing::MASTER_KEY_FILE)).unwrap();
    backup_of(&server.state, &file).await;
    std::fs::remove_dir_all(&server.state).unwrap();

    let out = server.run(
        &["restore", file.to_str().unwrap(), "--password-stdin"],
        &format!("{PASSWORD}\n"),
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(server.id(), id);
    let state = &server.state;
    assert_eq!(
        std::fs::read(state.join("images/playlists/0a1b2c.jpg")).unwrap(),
        b"an uploaded cover"
    );
    // RFC-013: the secrets are wrapped again, under a new master key.
    assert_ne!(
        std::fs::read(state.join(sealing::MASTER_KEY_FILE)).unwrap(),
        master_key
    );
    for wrapped in ["secrets/plex-token", "relay.key", "endpoint.key"] {
        assert!(
            sealing::is_wrapped(&std::fs::read(state.join(wrapped)).unwrap()),
            "{wrapped}"
        );
    }
    assert_eq!(
        Secrets::new(state)
            .get("plex-token")
            .await
            .unwrap()
            .as_deref(),
        Some("plex-secret-token")
    );
    // The own relay's key, as private as the server's.
    assert_eq!(
        identity::load_or_create_at(state, identity::RELAY_KEY_FILE, &Default::default())
            .unwrap()
            .public(),
        relay_key
    );
    let relay_mode = std::fs::metadata(state.join("relay.key"))
        .unwrap()
        .permissions();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&relay_mode) & 0o777,
        0o600
    );
    let shown = server.run(&["config", "show"], "");
    assert!(
        String::from_utf8_lossy(&shown.stdout).contains("watched_percent"),
        "{shown:?}"
    );
    let mode = std::fs::metadata(state).unwrap().permissions();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
        0o700
    );
    {
        let store = Store::open(state).await.unwrap();
        assert!(store.user_by_name("alice").await.unwrap().is_some());
        store.close().await;
    }
    let (_running, log) = Running::start(&server.config);
    assert!(log.contains(&id.0), "{log}");
}

/// The bytes of the backup `file`'s sealed part.
fn sealed_of(file: &Path) -> Vec<u8> {
    use std::io::Read as _;
    let mut zip = zip::ZipArchive::new(std::fs::File::open(file).unwrap()).unwrap();
    let mut bytes = Vec::new();
    zip.by_name(archive::SEALED)
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    bytes
}

/// A backup file around `sealed`, as a whole zip: what is tested is the
/// seal, not zip's own checks.
fn rezip(sealed: &[u8], out: &Path) {
    use std::io::Write as _;
    let stored =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut zip = zip::ZipWriter::new(std::fs::File::create(out).unwrap());
    zip.start_file(archive::README, stored).unwrap();
    zip.write_all(b"readme").unwrap();
    zip.start_file(archive::SEALED, stored).unwrap();
    zip.write_all(sealed).unwrap();
    zip.finish().unwrap();
}

/// A wrong password, a cut file, chunks reordered and a flipped byte are
/// each refused, and nothing is written: no state directory, nothing
/// left beside it.
#[tokio::test]
async fn a_wrong_password_or_a_damaged_backup_writes_nothing() {
    use spoolframe_server::backup::restore::{RestoreError, restore};
    use spoolframe_server::backup::sealed::{CHUNK, HEADER_LEN};
    let tmp = spoolframe_test_dir::TestDir::new("spoolframe-backup-damaged").await;
    let state = tmp.as_ref().join("state");
    lived_in(&state).await;
    // Bytes that do not compress, so the sealed part has several chunks.
    let mut padding = vec![0u8; 300_000];
    blake3::Hasher::new().finalize_xof().fill(&mut padding);
    std::fs::write(state.join("secrets/padding"), padding).unwrap();
    let file = tmp.as_ref().join("backup.zip");
    backup_of(&state, &file).await;
    let sealed = sealed_of(&file);
    let chunk = |n: usize| HEADER_LEN + n * (CHUNK + 16);
    assert!(sealed.len() > chunk(3), "{}", sealed.len());

    let mut cut = sealed.clone();
    cut.truncate(chunk(2));
    let mut reordered = sealed.clone();
    let (one, two) = (
        sealed[chunk(0)..chunk(1)].to_vec(),
        sealed[chunk(1)..chunk(2)].to_vec(),
    );
    reordered[chunk(0)..chunk(1)].copy_from_slice(&two);
    reordered[chunk(1)..chunk(2)].copy_from_slice(&one);
    let mut flipped = sealed.clone();
    flipped[chunk(1) + 100] ^= 0x40;
    let target = tmp.as_ref().join("restored");
    for (case, bytes, password) in [
        ("wrong password", sealed.clone(), "not the password"),
        ("cut", cut, PASSWORD),
        ("reordered", reordered, PASSWORD),
        ("flipped", flipped, PASSWORD),
    ] {
        let damaged = tmp.as_ref().join(format!("{case}.zip"));
        rezip(&bytes, &damaged);
        let result = restore(
            open(&damaged),
            &damaged,
            password.as_bytes(),
            &target,
            false,
        );
        assert!(
            matches!(result, Err(RestoreError::Backup(_))),
            "{case}: {result:?}"
        );
        assert!(!target.exists(), "{case}");
        let left: Vec<String> = std::fs::read_dir(tmp.as_ref())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("restor"))
            .collect();
        assert!(left.is_empty(), "{case}: {left:?}");
    }
    // The whole one restores.
    let whole = tmp.as_ref().join("whole.zip");
    rezip(&sealed, &whole);
    restore(open(&whole), &whole, PASSWORD.as_bytes(), &target, false).unwrap();
}

#[tokio::test]
async fn a_restore_never_runs_under_a_running_server_or_over_a_state_directory() {
    use spoolframe_server::backup::restore::{RestoreError, lock_state, restore};
    let tmp = spoolframe_test_dir::TestDir::new("spoolframe-backup-occupied").await;
    let state = tmp.as_ref().join("state");
    lived_in(&state).await;
    let file = tmp.as_ref().join("backup.zip");
    backup_of(&state, &file).await;

    let lock = lock_state(&state).unwrap();
    let result = restore(open(&file), &file, PASSWORD.as_bytes(), &state, true);
    assert!(
        matches!(result, Err(RestoreError::Running(_))),
        "{result:?}"
    );
    drop(lock);
    let result = restore(open(&file), &file, PASSWORD.as_bytes(), &state, false);
    assert!(
        matches!(result, Err(RestoreError::NotEmpty(_))),
        "{result:?}"
    );

    std::fs::write(state.join("marker"), b"was here").unwrap();
    let restored = restore(open(&file), &file, PASSWORD.as_bytes(), &state, true).unwrap();
    let aside = restored.moved_aside.unwrap();
    assert_eq!(std::fs::read(aside.join("marker")).unwrap(), b"was here");
    assert!(!state.join("marker").exists());
    assert!(state.join("endpoint.key").exists());
    // Nothing of the restore's is left beside what it restored.
    assert!(!state.join(".restore-journal").exists());
}

/// The backup a server is restored from is a copy of its key: the
/// restored server counts its key as saved, though the backup's own copy
/// of the database was made before the backup was recorded there.
#[tokio::test]
async fn a_restored_server_counts_its_key_as_saved() {
    use spoolframe_server::backup::restore::restore;
    let tmp = spoolframe_test_dir::TestDir::new("spoolframe-backup-restored-saved").await;
    let state = tmp.as_ref().join("state");
    lived_in(&state).await;
    let file = tmp.as_ref().join("backup.zip");
    backup_of(&state, &file).await;
    let target = tmp.as_ref().join("restored");
    let restored = restore(open(&file), &file, PASSWORD.as_bytes(), &target, false).unwrap();
    let store = Store::open(&target).await.unwrap();
    let saved = store
        .key_saved(&restored.manifest.endpoint_id.parse().unwrap())
        .await
        .unwrap();
    store.close().await;
    assert_eq!(saved.map(|s| s.by.as_str()), Some("backup"));
}

/// A runtime layer that does not load is what a restore replaces: it
/// never stops the restore, which reads no layer of the server's.
#[tokio::test]
async fn a_restore_replaces_a_runtime_layer_that_does_not_load() {
    let (tmp, server) = binary("backup-bad-runtime").await;
    lived_in(&server.state).await;
    let file = tmp.as_ref().join("backup.zip");
    backup_of(&server.state, &file).await;
    std::fs::write(server.state.join("runtime.ucl"), b"not ucl {").unwrap();
    let out = server.run(
        &[
            "restore",
            file.to_str().unwrap(),
            "--replace",
            "--password-stdin",
        ],
        &format!("{PASSWORD}\n"),
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        std::fs::read(server.state.join("runtime.ucl")).unwrap(),
        b"watch { watched_percent = 85; }\n"
    );
}

/// The server holds its state directory's lock: the CLI's restore says
/// so, and changes nothing.
#[tokio::test]
async fn the_cli_will_not_restore_under_a_running_server() {
    let (tmp, server) = binary("backup-live").await;
    lived_in(&server.state).await;
    let file = tmp.as_ref().join("backup.zip");
    backup_of(&server.state, &file).await;
    let _running = Running::start(&server.config);
    let out = server.run(
        &[
            "restore",
            file.to_str().unwrap(),
            "--replace",
            "--password-stdin",
        ],
        &format!("{PASSWORD}\n"),
    );
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("is running"),
        "{out:?}"
    );
}

/// The words `identity phrase` prints, and its server id, give back the
/// same identity on an empty state directory.
#[tokio::test]
async fn the_recovery_phrase_restores_the_same_identity() {
    let (_tmp, server) = binary("backup-phrase").await;
    let id = server.id();
    let out = server.run(&["identity", "phrase"], "");
    assert!(out.status.success(), "{out:?}");
    let printed = String::from_utf8(out.stdout).unwrap();
    let words: Vec<&str> = printed
        .lines()
        .filter_map(|l| l.trim().split_once(". "))
        .filter(|(n, _)| n.parse::<u8>().is_ok())
        .map(|(_, w)| w)
        .collect();
    assert_eq!(words.len(), 24, "{printed}");
    let server_id = &id.1;
    assert!(printed.contains(server_id.as_str()));

    std::fs::remove_dir_all(&server.state).unwrap();
    let out = server.run(
        &["identity", "restore", "--stdin"],
        &format!("{}\n{server_id}\n", words.join(" ")),
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(server.id(), id);
    // The operator holds the phrase: the key counts as saved by it.
    let store = Store::open(&server.state).await.unwrap();
    let saved = store.key_saved(&id.0.parse().unwrap()).await.unwrap();
    store.close().await;
    assert_eq!(saved.map(|s| s.by.as_str()), Some("phrase"));
    // Another identity is not written over without --replace.
    std::fs::remove_dir_all(&server.state).unwrap();
    server.id();
    let out = server.run(
        &["identity", "restore", "--stdin"],
        &format!("{}\n{server_id}\n", words.join(" ")),
    );
    assert!(!out.status.success(), "{out:?}");
    assert_ne!(server.id(), id);
}

#[tokio::test]
async fn the_admin_api_s_phrase_is_the_key_s_and_needs_a_recent_admin() {
    let (addr, root, _token, dir) = served_backups("backup-phrase-api").await;
    let phrase = root.recovery_phrase().await.unwrap();
    let key = identity::load_existing(dir.as_ref(), &Default::default())
        .unwrap()
        .unwrap();
    let words = phrase.words.join(" ");
    let back = spoolframe_server::backup::phrase::key(&words).unwrap();
    assert_eq!(back.public(), key.public());
    assert_eq!(phrase.endpoint_id, key.public().to_string());
    assert_eq!(phrase.server_id, crate::admin::SERVER_ID);
    // Neither the phrase nor a word as Debug prints a string: a bare word
    // such as "face" or "fade" can be in the endpoint id's hex by chance.
    let shown = format!("{phrase:?}");
    assert!(!shown.contains(&words), "{shown}");
    for word in &phrase.words {
        assert!(!shown.contains(&format!("\"{word}\"")), "{shown}");
    }

    root.user_add(NewUser {
        username: "bob".into(),
        display_name: None,
        password: "battery staple".into(),
        role: Role::Consumer,
    })
    .await
    .unwrap();
    let bob = anonymous(addr)
        .await
        .login(creds("bob", "battery staple"))
        .await
        .unwrap()
        .token;
    let bob = with_token(addr, &bob).await;
    assert_eq!(
        code(bob.recovery_phrase().await.unwrap_err()),
        error_code::FORBIDDEN
    );
    assert_eq!(
        code(bob.recovery_phrase_saved().await.unwrap_err()),
        error_code::FORBIDDEN
    );
    assert_eq!(
        code(bob.backup_saved().await.unwrap_err()),
        error_code::FORBIDDEN
    );
    age(dir.as_ref(), "root").await;
    assert_eq!(
        code(root.recovery_phrase().await.unwrap_err()),
        error_code::RECENT_SIGN_IN_REQUIRED
    );
    assert_eq!(
        code(root.backup_saved().await.unwrap_err()),
        error_code::RECENT_SIGN_IN_REQUIRED
    );
}

#[tokio::test]
async fn the_banner_clears_once_the_phrase_is_saved() {
    let (_addr, root, _token, _dir) = served_backups("backup-banner-phrase").await;
    root.recovery_phrase().await.unwrap();
    // Seen is not saved.
    assert!(root.backup_nudge().await.unwrap().show);
    root.recovery_phrase_saved().await.unwrap();
    let nudge = root.backup_nudge().await.unwrap();
    assert!(!nudge.show);
    assert_eq!(nudge.saved_by, Some(KeySavedBy::Phrase));
}

/// Neither a backup's password nor the recovery phrase is ever logged,
/// at debug level either.
#[tokio::test]
async fn secrets_never_appear_in_the_log() {
    let (_tmp, server) = binary("backup-log").await;
    let mut verbose = server_with(&server.config);
    verbose.arg("-v");
    let (running, log) = Running::start_command(verbose);
    let admin = admin_addr(&server.config);
    let token = anonymous(admin)
        .await
        .setup(setup(&setup_code(&log), "root", "correct horse"))
        .await
        .unwrap()
        .token;
    let root = with_token(admin, &token).await;
    let password = "zebra-quartz-lantern-9137";
    let made = root.backup_create(Some(password.into())).await.unwrap();
    let phrase = root.recovery_phrase().await.unwrap();
    let words = phrase.words.join(" ");
    let kept = running.1.clone();
    running.stop();
    // Time for the reader thread to take the last lines.
    std::thread::sleep(std::time::Duration::from_millis(300));
    let log = kept.lock().clone();
    assert!(
        log.contains(&made.file_name) || log.contains("backup"),
        "{log}"
    );
    assert!(!log.contains(password), "{log}");
    assert!(!log.contains(&words), "{log}");
    assert!(!log.contains(&phrase.words[..3].join(" ")), "{log}");
}

/// A server's recovery phrase is never valid BIP-39: an app refuses it,
/// as any BIP-39 reader does, and still the server reads its key back.
#[test]
fn an_app_refuses_a_server_s_recovery_phrase() {
    use spoolframe_server::backup::phrase;
    let key = iroh::SecretKey::generate();
    let words = phrase::words(&key).join(" ");
    assert!(bip39::Mnemonic::parse_in_normalized(bip39::Language::English, &words).is_err());
    assert_eq!(
        spoolframe_client_sdk::PortableRoot::recover(&words).unwrap_err(),
        spoolframe_client_sdk::PhraseError::Checksum
    );
    let back = phrase::key(&words).unwrap();
    assert_eq!(back.to_bytes(), key.to_bytes());
}

/// A person's root phrase, as an app makes it, typed into the server is
/// refused by name.
#[test]
fn the_server_refuses_a_person_s_recovery_phrase() {
    use spoolframe_server::backup::phrase;
    let (_root, personal) = spoolframe_client_sdk::PortableRoot::generate().unwrap();
    let words = personal.words().join(" ");
    assert_eq!(
        phrase::key(&words).unwrap_err(),
        phrase::PhraseError::PersonalPhrase
    );
}

/// A restore holds the state directory's lock from start to end, so no
/// server starts under it while it checks the backup.
#[tokio::test]
async fn a_restore_holds_the_state_directory_s_lock_throughout() {
    use spoolframe_server::backup::restore::restore;
    let tmp = spoolframe_test_dir::TestDir::new("spoolframe-backup-holds-lock").await;
    let state = tmp.as_ref().join("state");
    lived_in(&state).await;
    let file = tmp.as_ref().join("backup.zip");
    backup_with(&state, &file, SLOW).await.unwrap();
    let target = tmp.as_ref().join("restored");
    let restoring = {
        let target = target.clone();
        std::thread::spawn(move || restore(open(&file), &file, PASSWORD.as_bytes(), &target, false))
    };
    let mut held = false;
    while !restoring.is_finished() {
        held |= lock_held(&target);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    restoring.join().unwrap().unwrap();
    assert!(held);
    assert!(!lock_held(&target));
}

/// What a restore cut off by a crash left, the backup's files in the
/// clear, is removed by the next one.
#[tokio::test]
async fn a_restore_removes_what_a_cut_off_restore_left() {
    use spoolframe_server::backup::restore::restore;
    let tmp = spoolframe_test_dir::TestDir::new("spoolframe-backup-stale-staging").await;
    let state = tmp.as_ref().join("state");
    lived_in(&state).await;
    let file = tmp.as_ref().join("backup.zip");
    backup_of(&state, &file).await;
    let target = tmp.as_ref().join("restored");
    let left = target.join(".restoring-0123456789abcdef");
    std::fs::create_dir_all(&left).unwrap();
    std::fs::write(left.join(".staging"), b"").unwrap();
    std::fs::write(left.join("spoolframe.db"), b"password hashes").unwrap();
    restore(open(&file), &file, PASSWORD.as_bytes(), &target, false).unwrap();
    assert!(!left.exists());
    assert!(target.join("endpoint.key").exists());
}

/// The directory the old state goes into is a new one no one could
/// guess or plant: links named as the old names were are never followed,
/// and nothing they lead to is changed.
#[tokio::test]
async fn a_restore_never_moves_the_old_state_through_a_planted_link() {
    use spoolframe_server::backup::restore::restore;
    use std::os::unix::fs::PermissionsExt as _;
    let tmp = spoolframe_test_dir::TestDir::new("spoolframe-backup-planted").await;
    let state = tmp.as_ref().join("state");
    lived_in(&state).await;
    let file = tmp.as_ref().join("backup.zip");
    backup_of(&state, &file).await;
    let elsewhere = tmp.as_ref().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o755)).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    for t in now - 2..now + 30 {
        std::os::unix::fs::symlink(&elsewhere, state.join(format!(".before-restore-{t}"))).unwrap();
    }
    let restored = restore(open(&file), &file, PASSWORD.as_bytes(), &state, true).unwrap();
    let aside = restored.moved_aside.unwrap();
    assert!(std::fs::symlink_metadata(&aside).unwrap().is_dir());
    assert!(std::fs::read_dir(&elsewhere).unwrap().next().is_none());
    let mode = std::fs::metadata(&elsewhere).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
}

/// A move that fails part way puts everything back: the old state where
/// it was, the backup's files out, and the error says it was undone.
#[tokio::test]
async fn a_restore_that_fails_part_way_is_undone() {
    use spoolframe_server::backup::restore::{RestoreError, Undo, restore};
    use std::os::unix::fs::PermissionsExt as _;
    // SAFETY: reads only.
    if unsafe { libc::geteuid() } == 0 {
        // Root moves any directory: the failure cannot be made.
        return;
    }
    let tmp = spoolframe_test_dir::TestDir::new("spoolframe-backup-undone").await;
    let state = tmp.as_ref().join("state");
    lived_in(&state).await;
    let file = tmp.as_ref().join("backup.zip");
    backup_of(&state, &file).await;
    // Another key than the backup's, written as `identity restore`
    // would: a start no longer makes one beside a server's data.
    std::fs::remove_file(state.join("endpoint.key")).unwrap();
    identity::write_key(
        &state,
        identity::KEY_FILE,
        &iroh::SecretKey::generate(),
        &Default::default(),
    )
    .unwrap();
    let key = std::fs::read(state.join("endpoint.key")).unwrap();
    // A directory cannot move to another parent without write access to
    // it, and it moves last: everything before it has moved.
    let stuck = state.join("zzz-stuck");
    std::fs::create_dir(&stuck).unwrap();
    std::fs::write(stuck.join("kept"), b"kept").unwrap();
    std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o500)).unwrap();
    let before = files_under(&state);

    let result = restore(open(&file), &file, PASSWORD.as_bytes(), &state, true);
    std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        matches!(
            result,
            Err(RestoreError::Failed {
                undo: Undo::Done,
                ..
            })
        ),
        "{result:?}"
    );
    let after: Vec<String> = files_under(&state)
        .into_iter()
        .filter(|f| f != ".lock")
        .collect();
    assert_eq!(after, before);
    assert_eq!(std::fs::read(state.join("endpoint.key")).unwrap(), key);
    let names: Vec<String> = std::fs::read_dir(&state)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        !names
            .iter()
            .any(|n| n.starts_with(".before-restore-") || n.starts_with(".restoring-")),
        "{names:?}"
    );
}

/// The server takes its state directory's lock before it reads or makes
/// anything there: under a restore it makes no key.
#[tokio::test]
async fn a_server_under_a_restore_s_lock_makes_no_key() {
    use spoolframe_server::backup::restore::lock_state;
    let (_tmp, server) = binary("backup-lock-first").await;
    std::fs::create_dir_all(&server.state).unwrap();
    let _lock = lock_state(&server.state).unwrap();
    let out = server.run(&[], "");
    assert!(!out.status.success(), "{out:?}");
    assert!(!server.state.join("endpoint.key").exists());
    assert!(!server.state.join("server.id").exists());
}

/// `identity restore` holds the lock while it waits for the words, so no
/// server starts under it.
#[tokio::test]
async fn identity_restore_holds_the_state_directory_s_lock() {
    use std::io::Write as _;
    let (_tmp, server) = binary("backup-identity-lock").await;
    let key = iroh::SecretKey::generate();
    let words = spoolframe_server::backup::phrase::words(&key).join(" ");
    let server_id = spoolframe_protocol::ServerId::from_bytes([3; 10]);
    let mut child = server_with(&server.config)
        .args(["identity", "restore", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut held = false;
    for _ in 0..600 {
        if lock_held(&server.state) {
            held = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{words}\n{server_id}").unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    assert!(held);
    assert!(out.status.success(), "{out:?}");
    // Wrapped (RFC-013), and the same key.
    let on_disk = std::fs::read(server.state.join("endpoint.key")).unwrap();
    assert!(sealing::is_wrapped(&on_disk));
    assert_eq!(
        identity::load_or_create(&server.state, &Default::default())
            .unwrap()
            .public(),
        key.public()
    );
}

/// `secrets seal` (RFC-013) with `secrets.sealing = off` and no sealed
/// key to take out of use has nothing to do, and does nothing: no master
/// key, no sealed key, the secrets as they were. The server keeps its key
/// plain and wraps what is in the clear at its own start. So it needs
/// neither systemd-creds nor a state directory root alone may change.
#[tokio::test]
async fn secrets_seal_with_sealing_off_and_no_sealed_key_does_nothing() {
    use std::io::Write as _;
    let (tmp, server) = binary("seal-off").await;
    lived_in(&server.state).await;
    std::fs::OpenOptions::new()
        .append(true)
        .open(&server.config)
        .unwrap()
        .write_all(b"\nsecrets { sealing = \"off\"; }\n")
        .unwrap();
    let credential = tmp.as_ref().join("credstore").join("spoolframe-master-key");
    let token = std::fs::read(server.state.join("secrets/plex-token")).unwrap();
    let out = server.run(
        &[
            "secrets",
            "seal",
            "--credential",
            credential.to_str().unwrap(),
        ],
        "",
    );
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("nothing to do"),
        "{out:?}"
    );
    assert!(!credential.exists());
    assert_eq!(
        std::fs::read(server.state.join("secrets/plex-token")).unwrap(),
        token
    );
}
