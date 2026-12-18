//! Searching, downloading and removing against a stand-in site on
//! loopback (wiremock) answering with recorded responses: never the real
//! API.

use spoolframe_media::sandbox::Tool;
use spoolframe_types::{
    LibraryId, MediaKind, Namespace, SubtitleSourceState, SubtitleSourceStatus, SubtitleSync,
};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::principal::Principal;
use crate::store::test_helpers::{TestStore, test_store};
use crate::store::users::LocalUserId;
use crate::subtitle_sync::{FfmpegSpeech, SyncSettings};
use crate::test_support::{FakeCatalog, fake_ffprobe, movie};

const SEARCH: &str =
    include_str!("../../../spoolframe-server/tests/fixtures/opensubtitles/search.json");
const SUBDL_SEARCH: &str = crate::subdl::tests::SEARCH;

/// An SRT in CP-1251, as many old Russian subtitles are.
const RUSSIAN: &str = "1\r\n00:00:01,000 --> 00:00:02,500\r\nПривет, мир\r\n\r\n\
                       2\r\n00:00:03,000 --> 00:00:04,000\r\nКак дела?\r\n";

fn asker(n: u128, admin: bool, name: &str) -> Asker {
    Asker {
        actor: Actor {
            principal: Principal::LocalUser(LocalUserId::from_uuid(uuid::Uuid::from_u128(n))),
            admin,
            federated: false,
        },
        name: name.into(),
    }
}

fn alice() -> Asker {
    asker(1, false, "Alice")
}

/// M8-01: half a site account's day, and never fewer than five, is kept
/// for this server's own users; what the site said holds until its day
/// resets, and nothing is kept back before it said anything.
#[test]
fn a_pair_takes_no_more_than_half_an_account_s_day() {
    let said = |used: Option<u32>, remaining: u32| AccountSaid {
        used,
        remaining,
        resets_at: Some(2_000),
        at: 1_000,
    };
    assert!(!kept_for_own_users(None, 0, 0, 1_000));
    assert!(!kept_for_own_users(Some(said(Some(400), 600)), 0, 0, 1_500));
    assert!(kept_for_own_users(Some(said(Some(500), 500)), 0, 0, 1_500));
    assert!(!kept_for_own_users(Some(said(None, 6)), 0, 0, 1_500));
    assert!(kept_for_own_users(Some(said(None, 5)), 0, 0, 1_500));
    assert!(kept_for_own_users(Some(said(Some(18), 2)), 0, 0, 1_500));
    // The site's day reset: what it said no longer holds.
    assert!(!kept_for_own_users(Some(said(Some(500), 0)), 0, 0, 2_000));
    let unreset = AccountSaid {
        resets_at: None,
        ..said(None, 0)
    };
    assert!(kept_for_own_users(
        Some(unreset),
        0,
        0,
        1_000 + DAY_SECS - 1
    ));
    assert!(!kept_for_own_users(Some(unreset), 0, 0, 1_000 + DAY_SECS));
    // Z8-05: downloads asked whose answers never came count as spent,
    // everyone's; five of the pair's own keep it back with nothing said
    // (W2), every pair's together do not.
    assert!(kept_for_own_users(Some(said(None, 6)), 1, 0, 1_500));
    assert!(!kept_for_own_users(None, 4, 4, 1_000));
    assert!(kept_for_own_users(None, 5, 5, 1_000));
    assert!(!kept_for_own_users(None, 5, 0, 1_000));
}

fn bob() -> Asker {
    asker(2, false, "Bob")
}

fn root() -> Asker {
    asker(3, true, "Root")
}

struct Fixture {
    downloads: SubtitleDownloads,
    catalog: Arc<FakeCatalog>,
    prober: Arc<Prober>,
    timings: Arc<SubtitleTimings>,
    site: MockServer,
    media: PathBuf,
    store: TestStore,
    _tmp: spoolframe_test_dir::TestDir,
}

/// OpenSubtitles at `site`'s `/api/v1`.
fn opensubtitles_at(site: &MockServer) -> SiteSettings {
    SiteSettings {
        languages: vec!["en".into()],
        kind: SiteKind::OpenSubtitles(opensubtitles::Account {
            api_url: url::Url::parse(&format!("{}/api/v1", site.uri())).unwrap(),
            username: None,
            password: None,
        }),
    }
}

/// SubDL at `site`'s `/subdl/api/v1`, its files at `/subtitle/…`.
fn subdl_at(site: &MockServer) -> SiteSettings {
    SiteSettings {
        languages: vec!["en".into()],
        kind: SiteKind::SubDl(subdl::Account {
            api_url: url::Url::parse(&format!("{}/subdl/api/v1", site.uri())).unwrap(),
            download_url: url::Url::parse(&site.uri()).unwrap(),
            api_key: "subdl-key".into(),
        }),
    }
}

fn settings(site: &MockServer, limit: u32) -> Settings {
    Settings {
        sites: vec![opensubtitles_at(site)],
        daily_limit_per_user: limit,
        daily_limit_per_peer: limit,
    }
}

async fn fixture(test: &str, limit: u32) -> Fixture {
    fixture_with(test, |site| settings(site, limit)).await
}

async fn fixture_with(test: &str, settings: impl FnOnce(&MockServer) -> Settings) -> Fixture {
    let tmp = spoolframe_test_dir::TestDir::new(&format!("spoolframe-subdl-{test}")).await;
    let dir = tmp.path().to_path_buf();
    let store = test_store(&format!("subdl-{test}")).await;
    let media = dir.join("media").join("Alien.mkv");
    std::fs::create_dir_all(media.parent().unwrap()).unwrap();
    // Large enough to be hashed: 128 KiB and more.
    std::fs::write(&media, vec![7u8; 200 * 1024]).unwrap();
    let catalog = Arc::new(FakeCatalog::new(media.clone()));
    let prober = Arc::new(Prober::new(
        Tool::unconfined(fake_ffprobe(&dir, "mkv-forced-subs.json")),
        Duration::from_secs(10),
    ));
    let timings = Arc::new(
        SubtitleTimings::new(
            store.clone(),
            Tool::unconfined("/nonexistent/ffmpeg"),
            Arc::new(FfmpegSpeech(Tool::unconfined("/nonexistent/ffmpeg"))),
            &SyncSettings {
                at_once: 1,
                dir: dir.join("state").join("subtitles"),
                speech_dir: dir.join("state").join("speech"),
            },
        )
        .unwrap(),
    );
    let site = MockServer::start().await;
    let downloads = SubtitleDownloads::new(
        store.clone(),
        catalog.clone(),
        prober.clone(),
        timings.clone(),
        dir.join("state").join("subtitles").join("downloaded"),
        settings(&site),
    )
    .unwrap();
    Fixture {
        downloads,
        catalog,
        prober,
        timings,
        site,
        media,
        store,
        _tmp: tmp,
    }
}

impl Fixture {
    async fn answers_search(&self) {
        Mock::given(method("GET"))
            .and(path("/api/v1/subtitles"))
            .respond_with(ResponseTemplate::new(200).set_body_string(SEARCH))
            .mount(&self.site)
            .await;
    }

    /// Serves file `file_id` as `bytes`, the account then having
    /// `remaining` downloads.
    async fn serves(&self, file_id: u64, bytes: Vec<u8>, remaining: i64) {
        Mock::given(method("POST"))
            .and(path("/api/v1/download"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({ "file_id": file_id }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "link": format!("{}/files/{file_id}", self.site.uri()),
                "requests": 20 - remaining,
                "remaining": remaining,
                "reset_time_utc": "2030-01-01T00:00:00.000Z"
            })))
            .mount(&self.site)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/files/{file_id}")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes))
            .mount(&self.site)
            .await;
    }

    async fn subdl_answers_search(&self) {
        Mock::given(method("GET"))
            .and(path("/subdl/api/v1/subtitles"))
            .respond_with(ResponseTemplate::new(200).set_body_string(SUBDL_SEARCH))
            .mount(&self.site)
            .await;
    }

    /// Serves SubDL's file at `path` as `bytes`.
    async fn subdl_serves(&self, file: &str, bytes: Vec<u8>) {
        Mock::given(method("GET"))
            .and(path(file))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes))
            .mount(&self.site)
            .await;
    }

    async fn subtitles(&self) -> Vec<SubtitleStream> {
        self.prober
            .describe(&self.media)
            .await
            .unwrap()
            .subtitles
            .clone()
    }

    async fn site_calls(&self, to: &str) -> usize {
        self.site
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == to)
            .count()
    }
}

fn film() -> MediaId {
    movie().id().clone()
}

/// Hash matches first; then by rating and downloads; machine-translated
/// and AI-made after people's, each marked.
#[tokio::test]
async fn results_come_hash_matches_first_and_machine_made_last() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("order", 0).await;
        f.answers_search().await;
        let found = f
            .downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        assert_eq!(found.languages, ["en"]);
        let ids: Vec<&str> = found.results.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "opensubtitles:101",
                "opensubtitles:102",
                "opensubtitles:103",
                "opensubtitles:104"
            ]
        );
        assert!(found.results.iter().all(|r| r.source == "opensubtitles"));
        assert_eq!(
            found.sources,
            [SubtitleSourceStatus {
                source: "opensubtitles".into(),
                state: SubtitleSourceState::Found { found: 4 },
            }]
        );
        assert!(found.results[0].hash_match);
        assert_eq!(found.results[1].rating, Some(91));
        assert_eq!(found.results[1].format.as_deref(), Some("ass"));
        assert_eq!(found.results[2].origin, SubtitleOrigin::MachineTranslated);
        assert_eq!(found.results[3].origin, SubtitleOrigin::Ai);
        assert_eq!(found.results[0].fps_milli, Some(23_976));
        assert!(found.results[3].forced);
        assert!(!found.results[0].forced);
    })
    .await
}

/// Opening the menu twice asks the site once; a day later, again.
#[tokio::test]
async fn a_search_is_kept_a_day() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("kept", 0).await;
        f.answers_search().await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        f.downloads
            .search(&film(), Some("EN"), &alice().actor)
            .await
            .unwrap();
        assert_eq!(f.site_calls("/api/v1/subtitles").await, 1);
        f.store.clock().advance(SEARCH_LIFE);
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        assert_eq!(f.site_calls("/api/v1/subtitles").await, 2);
    })
    .await
}

/// A film without ids is searched by its hash, title and year; one with
/// an IMDb id by the hash and that id.
#[tokio::test]
async fn a_film_is_searched_by_its_hash_and_id_or_title() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("query", 0).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/subtitles"))
            .and(query_param("query", "alien"))
            .and(query_param("year", "1979"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"data":[]}"#))
            .expect(1)
            .mount(&f.site)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/subtitles"))
            .and(query_param("imdb_id", "78748"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"data":[]}"#))
            .expect(1)
            .mount(&f.site)
            .await;
        f.downloads
            .search(&film(), Some("en"), &alice().actor)
            .await
            .unwrap();
        f.catalog
            .give_ids(&film(), &["imdb://tt0078748", "tmdb://348"]);
        f.downloads
            .search(&film(), Some("fr"), &alice().actor)
            .await
            .unwrap();
        let asked = f.site.received_requests().await.unwrap();
        let hash = opensubtitles::movie_hash(&f.media).unwrap().unwrap();
        for request in &asked {
            let pairs: HashMap<_, _> = request.url.query_pairs().into_owned().collect();
            assert_eq!(pairs.get("moviehash"), Some(&hash));
        }
        let by_id: HashMap<_, _> = asked[1].url.query_pairs().into_owned().collect();
        assert!(!by_id.contains_key("tmdb_id") && !by_id.contains_key("query"));
    })
    .await
}

/// An episode with no id of its own is searched by its show's, with the
/// season and episode.
#[tokio::test]
async fn an_episode_is_searched_by_its_show_s_id_with_its_numbers() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("episode", 0).await;
        let show = MediaId::new(Namespace::Plex, MediaKind::Show, "10").unwrap();
        let episode = MediaId::new(Namespace::Plex, MediaKind::Episode, "15").unwrap();
        crate::test_support::write_episode(&f.media, "15");
        f.catalog.give_ids(&show, &["tmdb://63639"]);
        Mock::given(method("GET"))
            .and(path("/api/v1/subtitles"))
            .and(query_param("parent_tmdb_id", "63639"))
            .and(query_param("season_number", "2"))
            .and(query_param("episode_number", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"data":[]}"#))
            .expect(1)
            .mount(&f.site)
            .await;
        f.downloads
            .search(&episode, None, &alice().actor)
            .await
            .unwrap();
    })
    .await
}

#[tokio::test]
async fn a_bad_language_is_refused_before_the_site_is_asked() {
    let f = fixture("language", 0).await;
    assert!(matches!(
        f.downloads
            .search(&film(), Some("en&imdb_id=1"), &alice().actor)
            .await,
        Err(DownloadError::InvalidInput(_))
    ));
    assert_eq!(f.site_calls("/api/v1/subtitles").await, 0);
}

/// A CP-1251 SRT is kept as UTF-8, is a track of the film at once for
/// everyone, after the file's own; the same result again is the same
/// track, at no cost.
#[tokio::test]
async fn a_download_is_a_track_at_once_and_only_once() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("download", 0).await;
        f.answers_search().await;
        let (cp1251, _, _) = encoding_rs::WINDOWS_1251.encode(RUSSIAN);
        f.serves(103, cp1251.into_owned(), 19).await;
        let own = f.subtitles().await.len();
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let got = f
            .downloads
            .download(&film(), "opensubtitles:103", &alice())
            .await
            .unwrap();
        assert_eq!(got.track as usize, own);
        assert_eq!(got.account_remaining, Some(19));
        assert_eq!(got.user_remaining, None);
        let download = got.subtitle.download.clone().unwrap();
        assert_eq!(
            (download.by.as_str(), download.origin, download.can_remove),
            ("Alice", SubtitleOrigin::MachineTranslated, true)
        );
        assert!(got.subtitle.external);
        assert_eq!(got.subtitle.language.as_deref(), Some("en"));

        let subtitles = f.subtitles().await;
        assert_eq!(subtitles.len(), own + 1);
        let SubtitleSource::External { path } = &subtitles[own].source else {
            panic!("not a file");
        };
        assert!(path.starts_with(f.downloads.dir()));
        let kept = std::fs::read(path).unwrap();
        assert_eq!(std::str::from_utf8(&kept).unwrap(), RUSSIAN);

        // Bob sees it too, and may not remove it; Alice's again is the same.
        let descriptor = f.prober.describe(&f.media).await.unwrap();
        let seen = f
            .downloads
            .downloads(&film(), &descriptor, &bob().actor)
            .await
            .unwrap();
        assert!(seen[own].as_ref().is_some_and(|d| !d.can_remove));
        let again = f
            .downloads
            .download(&film(), "opensubtitles:103", &bob())
            .await
            .unwrap();
        assert_eq!(again.track, got.track);
        assert_eq!(f.site_calls("/api/v1/download").await, 1);
        let searched = f
            .downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        assert!(
            searched
                .results
                .iter()
                .any(|r| r.id == "opensubtitles:103" && r.downloaded)
        );
    })
    .await
}

/// A forced result stays forced once downloaded: the track plays as
/// foreign parts only, not as the whole dialogue.
#[tokio::test]
async fn a_forced_download_is_a_forced_track() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("forced", 0).await;
        f.answers_search().await;
        f.serves(104, RUSSIAN.as_bytes().to_vec(), 19).await;
        f.serves(103, RUSSIAN.as_bytes().to_vec(), 18).await;
        let own = f.subtitles().await.len();
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let forced = f
            .downloads
            .download(&film(), "opensubtitles:104", &alice())
            .await
            .unwrap();
        let plain = f
            .downloads
            .download(&film(), "opensubtitles:103", &alice())
            .await
            .unwrap();
        let subtitles = f.subtitles().await;
        assert!(subtitles[forced.track as usize].forced);
        assert_eq!(subtitles[forced.track as usize].role, SubtitleRole::Forced);
        assert!(!subtitles[plain.track as usize].forced);
        assert!(forced.track as usize >= own && plain.track as usize >= own);
    })
    .await
}

/// One not found by the hash is synced; one found by it is not.
#[tokio::test]
async fn only_a_download_not_matched_by_hash_is_synced() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("sync", 0).await;
        f.answers_search().await;
        f.serves(101, RUSSIAN.as_bytes().to_vec(), 5).await;
        f.serves(102, RUSSIAN.as_bytes().to_vec(), 4).await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let matched = f
            .downloads
            .download(&film(), "opensubtitles:101", &alice())
            .await
            .unwrap();
        let other = f
            .downloads
            .download(&film(), "opensubtitles:102", &alice())
            .await
            .unwrap();
        let descriptor = f.prober.describe(&f.media).await.unwrap();
        let timings = f.timings.timings(&descriptor).await;
        assert_eq!(
            timings[matched.track as usize].as_ref().unwrap().sync,
            SubtitleSync::Original
        );
        // Syncing, or (no ffmpeg in this test) failed: it was synced.
        assert_ne!(
            timings[other.track as usize].as_ref().unwrap().sync,
            SubtitleSync::Original
        );
    })
    .await
}

/// A download being synced (its media file described, which a slow mount
/// can hold up) holds neither the site nor its downloader's limit: the
/// next download from the site is kept meanwhile.
#[tokio::test]
async fn a_download_being_synced_does_not_hold_up_the_next() {
    crate::catalog::scope::as_person(async move {
        let f = Arc::new(fixture("sync-apart", 0).await);
        f.answers_search().await;
        f.serves(101, RUSSIAN.as_bytes().to_vec(), 5).await;
        f.serves(102, RUSSIAN.as_bytes().to_vec(), 4).await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let holds = f.downloads.holds.clone();
        holds.syncing.hold();
        let first = tokio::spawn(crate::catalog::scope::carry({
            let f = f.clone();
            async move {
                f.downloads
                    .download(&film(), "opensubtitles:102", &alice())
                    .await
            }
        }));
        holds.syncing.until_at_it(1).await;
        let next = tokio::time::timeout(
            Duration::from_secs(10),
            f.downloads.download(&film(), "opensubtitles:101", &alice()),
        )
        .await;
        holds.syncing.let_go();
        assert!(matches!(next, Ok(Ok(_))), "{next:?}");
        first.await.unwrap().unwrap();
    })
    .await
}

/// A site whose client cannot be made at start (no CA roots) does not
/// stop the server: it starts with no site, as a live change to such
/// settings leaves them unused.
#[tokio::test]
async fn a_site_without_a_client_at_start_leaves_downloads_off() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("no-roots", 0).await;
        let started = SubtitleDownloads::new_making(
            f.store.clone(),
            f.catalog.clone(),
            f.prober.clone(),
            f.timings.clone(),
            f.downloads.dir().to_owned(),
            settings(&f.site, 0),
            |_| Err("no CA roots".into()),
        )
        .unwrap();
        assert!(!started.is_on());
    })
    .await
}

#[tokio::test]
async fn a_result_no_search_offered_is_not_downloaded() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("unoffered", 0).await;
        assert!(matches!(
            f.downloads
                .download(&film(), "opensubtitles:101", &alice())
                .await,
            Err(DownloadError::NotFound(_))
        ));
        assert_eq!(f.site_calls("/api/v1/download").await, 0);
    })
    .await
}

/// With a limit of 2, a user's third download that day is refused for
/// them, and another user still may.
#[tokio::test]
async fn a_user_s_daily_limit_holds() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("limit", 2).await;
        f.answers_search().await;
        for id in [101, 102, 103, 104] {
            f.serves(id, RUSSIAN.as_bytes().to_vec(), 10).await;
        }
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let first = f
            .downloads
            .download(&film(), "opensubtitles:101", &alice())
            .await
            .unwrap();
        assert_eq!(first.user_remaining, Some(1));
        f.downloads
            .download(&film(), "opensubtitles:102", &alice())
            .await
            .unwrap();
        let third = f
            .downloads
            .download(&film(), "opensubtitles:103", &alice())
            .await;
        assert!(matches!(
            third,
            Err(DownloadError::QuotaExhausted {
                whose: QuotaOf::User,
                resets_at: Some(_),
                site: None,
            })
        ));
        f.downloads
            .download(&film(), "opensubtitles:103", &bob())
            .await
            .unwrap();
    })
    .await
}

#[tokio::test]
async fn an_exhausted_account_is_said_so() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("account", 0).await;
        f.answers_search().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/download"))
            .respond_with(ResponseTemplate::new(406).set_body_json(serde_json::json!({
                "remaining": 0,
                "message": "You have downloaded your allowed 5 subtitles for 24h.",
                "reset_time_utc": "2030-01-01T00:00:00.000Z"
            })))
            .mount(&f.site)
            .await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let since = f.store.now();
        assert!(matches!(
            f.downloads
                .download(&film(), "opensubtitles:101", &alice())
                .await,
            Err(DownloadError::QuotaExhausted {
                whose: QuotaOf::Account,
                resets_at: Some(1_893_456_000),
                site: Some(Source::OpenSubtitles),
            })
        ));
        // The day's count says the account has none left, until when.
        let usage = f.downloads.usage().await.unwrap();
        assert_eq!(
            said_since(usage.sites[0].account, since),
            Some(AccountSaid {
                used: None,
                remaining: 0,
                resets_at: Some(1_893_456_000),
                at: 0,
            })
        );
        assert_eq!(usage.sites[0].downloads, 0);
    })
    .await
}

/// `said`, checked to be said at `since` or later, its time then left
/// out of the comparison: the store's clock runs.
fn said_since(said: Option<AccountSaid>, since: i64) -> Option<AccountSaid> {
    said.map(|s| {
        assert!(s.at >= since, "said at {}, before {since}", s.at);
        AccountSaid { at: 0, ..s }
    })
}

/// The day's downloads: each site's, with its account's count as the
/// site said it at the last download, and each user's against the
/// limit, the most first.
#[tokio::test]
async fn the_day_s_downloads_are_counted_per_site_and_per_user() {
    crate::catalog::scope::as_person(async move {
        let f = fixture_with("usage", |site| Settings {
            sites: vec![opensubtitles_at(site), subdl_at(site)],
            daily_limit_per_user: 3,
            daily_limit_per_peer: 3,
        })
        .await;
        f.answers_search().await;
        f.subdl_answers_search().await;
        f.serves(101, RUSSIAN.as_bytes().to_vec(), 19).await;
        f.serves(102, RUSSIAN.as_bytes().to_vec(), 18).await;
        // Before any download, nothing is known of the accounts.
        let before = f.downloads.usage().await.unwrap();
        assert_eq!(
            before.sites,
            [
                SiteUsage {
                    source: Source::OpenSubtitles,
                    downloads: 0,
                    account: None,
                },
                SiteUsage {
                    source: Source::SubDl,
                    downloads: 0,
                    account: None,
                },
            ]
        );
        assert!(before.users.is_empty());
        let since = f.store.now();
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        f.downloads
            .download(&film(), "opensubtitles:101", &bob())
            .await
            .unwrap();
        f.downloads
            .download(&film(), "opensubtitles:102", &alice())
            .await
            .unwrap();
        // A removed download still counts: the site counted it.
        let removed = f.store.subtitle_downloads(&film()).await.unwrap();
        f.downloads
            .remove(&film(), &removed[1].id, &alice().actor)
            .await
            .unwrap();
        let usage = f.downloads.usage().await.unwrap();
        assert_eq!(usage.daily_limit_per_user, 3);
        assert_eq!(usage.sites[0].downloads, 2);
        assert_eq!(
            said_since(usage.sites[0].account, since),
            Some(AccountSaid {
                used: Some(2),
                remaining: 18,
                resets_at: Some(1_893_456_000),
                at: 0,
            })
        );
        assert_eq!(usage.sites[1].downloads, 0);
        assert_eq!(usage.sites[1].account, None);
        let user = |n: u128, name: &str, downloads, remaining| UserUsage {
            principal: asker(n, false, name).actor.principal.to_string(),
            name: name.into(),
            downloads,
            remaining,
        };
        assert_eq!(
            usage.users,
            [user(2, "Bob", 1, Some(2)), user(1, "Alice", 1, Some(2))]
        );
    })
    .await
}

/// A user an admin took downloading from can search, not download.
#[tokio::test]
async fn a_user_without_the_permission_searches_but_does_not_download() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("denied", 0).await;
        f.answers_search().await;
        f.store
            .set_may_download_subtitles(
                &alice().actor.principal.into(),
                false,
                &root().actor.principal,
            )
            .await
            .unwrap();
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        assert!(matches!(
            f.downloads
                .download(&film(), "opensubtitles:101", &alice())
                .await,
            Err(DownloadError::NotAllowed(_))
        ));
    })
    .await
}

/// Removed by its downloader, its file and track go and its result is
/// listed last, marked; another user may not remove one, an admin may.
#[tokio::test]
async fn a_download_is_removed_by_its_downloader_or_an_admin_only() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("remove", 0).await;
        f.answers_search().await;
        f.serves(101, RUSSIAN.as_bytes().to_vec(), 5).await;
        f.serves(102, RUSSIAN.as_bytes().to_vec(), 4).await;
        let own = f.subtitles().await.len();
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let first = f
            .downloads
            .download(&film(), "opensubtitles:101", &alice())
            .await
            .unwrap();
        let second = f
            .downloads
            .download(&film(), "opensubtitles:102", &alice())
            .await
            .unwrap();
        let first_id = first.subtitle.download.unwrap().id;
        let second_id = second.subtitle.download.unwrap().id;

        assert!(matches!(
            f.downloads
                .remove(&film(), &first_id.as_str().into(), &bob().actor)
                .await,
            Err(DownloadError::NotAllowed(_))
        ));
        f.downloads
            .remove(&film(), &first_id.as_str().into(), &alice().actor)
            .await
            .unwrap();
        // Gone already: done.
        f.downloads
            .remove(&film(), &first_id.as_str().into(), &alice().actor)
            .await
            .unwrap();
        let left = f.subtitles().await;
        assert_eq!(left.len(), own + 1);
        assert!(
            std::fs::read_dir(f.downloads.dir()).unwrap().count() == 1,
            "the removed file is gone"
        );
        let searched = f
            .downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let last = searched.results.last().unwrap();
        assert_eq!(
            (last.id.as_str(), last.rejected),
            ("opensubtitles:101", true)
        );

        f.downloads
            .remove(&film(), &second_id.as_str().into(), &root().actor)
            .await
            .unwrap();
        assert_eq!(f.subtitles().await.len(), own);
    })
    .await
}

/// A server started again gives each file its downloads, and drops a file
/// a download cut short left.
#[tokio::test]
async fn a_restart_restores_the_tracks() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("restore", 0).await;
        f.answers_search().await;
        f.serves(101, RUSSIAN.as_bytes().to_vec(), 5).await;
        let own = f.subtitles().await.len();
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        f.downloads
            .download(&film(), "opensubtitles:101", &alice())
            .await
            .unwrap();
        let stray = f
            .downloads
            .dir()
            .join(format!("{}.partial", uuid::Uuid::new_v4().simple()));
        std::fs::write(&stray, b"half").unwrap();

        let prober = Arc::new(Prober::new(
            Tool::unconfined(fake_ffprobe(f._tmp.path(), "mkv-forced-subs.json")),
            Duration::from_secs(10),
        ));
        let restarted = SubtitleDownloads::new(
            f.store.clone(),
            f.catalog.clone(),
            prober.clone(),
            f.timings.clone(),
            f.downloads.dir().to_owned(),
            Settings::default(),
        )
        .unwrap();
        assert_eq!(restarted.restore().await.unwrap(), 1);
        assert_eq!(
            prober.describe(&f.media).await.unwrap().subtitles.len(),
            own + 1
        );
        assert!(!stray.exists());
    })
    .await
}

#[tokio::test]
async fn without_a_site_nothing_is_asked() {
    let f = fixture("off", 0).await;
    f.downloads.configure(Settings::default()).await;
    assert!(!f.downloads.is_on());
    assert!(matches!(
        f.downloads.search(&film(), None, &alice().actor).await,
        Err(DownloadError::NoSource)
    ));
    assert!(matches!(
        f.downloads
            .download(&film(), "opensubtitles:101", &alice())
            .await,
        Err(DownloadError::NoSource)
    ));
}

/// Without the Internet a search fails, said as such.
#[tokio::test]
async fn an_unreachable_site_fails_the_search_cleanly() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("offline", 0).await;
        let mut settings = settings(&f.site, 0);
        let SiteKind::OpenSubtitles(account) = &mut settings.sites[0].kind else {
            unreachable!()
        };
        account.api_url = crate::opensubtitles::tests::nothing_listens();
        f.downloads.configure(settings).await;
        assert!(matches!(
            f.downloads.search(&film(), None, &alice().actor).await,
            Err(DownloadError::Site {
                site: Source::OpenSubtitles,
                error: SiteError::Unreachable(_)
            })
        ));
    })
    .await
}

/// A result for [`order`]: human-made, unrejected, rated `rating`.
fn ranked(id: &str, hash_match: bool, sdh: bool, forced: bool, rating: u8) -> SubtitleResult {
    SubtitleResult {
        id: id.into(),
        source: "opensubtitles".into(),
        release: String::new(),
        language: "en".into(),
        format: None,
        fps_milli: None,
        downloads: 0,
        rating: Some(rating),
        hearing_impaired: sdh,
        forced,
        origin: SubtitleOrigin::Human,
        hash_match,
        rejected: false,
        downloaded: false,
    }
}

/// `matched` (found by the hash, SDH), `sdh` (rated 90), `plain` (rated
/// 10) and `forced` (rated 95), ordered for `sdh` and `forced`
/// preferences: their ids.
fn ordered(sdh: SdhPreference, forced: ForcedPreference) -> Vec<String> {
    let mut results = vec![
        ranked("sdh", false, true, false, 90),
        ranked("plain", false, false, false, 10),
        ranked("matched", true, true, false, 0),
        ranked("forced", false, false, true, 95),
    ];
    let wanted = SubtitlePreferences {
        sdh,
        forced,
        ..SubtitlePreferences::default()
    };
    order(&mut results, &wanted);
    results.into_iter().map(|r| r.id).collect()
}

/// The defaults: after the hash match, the whole dialogue first, plain
/// before SDH, and forced ones last, whatever their rating.
#[test]
fn by_default_plain_comes_before_sdh_and_forced_after_both() {
    assert_eq!(
        ordered(SdhPreference::Accept, ForcedPreference::Accept),
        ["matched", "plain", "sdh", "forced"]
    );
}

#[test]
fn sdh_preferred_comes_first_after_the_hash_match() {
    assert_eq!(
        ordered(SdhPreference::Prefer, ForcedPreference::Accept),
        ["matched", "sdh", "plain", "forced"]
    );
}

/// "Only with" and "only without" filter: even a hash match goes.
#[test]
fn sdh_avoided_or_only_filters_the_results() {
    assert_eq!(
        ordered(SdhPreference::Avoid, ForcedPreference::Accept),
        ["plain", "forced"]
    );
    assert_eq!(
        ordered(SdhPreference::Only, ForcedPreference::Accept),
        ["matched", "sdh"]
    );
}

#[test]
fn forced_preferred_comes_first_after_the_hash_match() {
    assert_eq!(
        ordered(SdhPreference::Accept, ForcedPreference::Prefer),
        ["matched", "forced", "plain", "sdh"]
    );
}

#[test]
fn forced_avoided_or_only_filters_the_results() {
    assert_eq!(
        ordered(SdhPreference::Accept, ForcedPreference::Avoid),
        ["matched", "plain", "sdh"]
    );
    assert_eq!(
        ordered(SdhPreference::Accept, ForcedPreference::Only),
        ["forced"]
    );
}

/// The asker's own preferences order their search: Alice, who wants no
/// SDH, is not offered OpenSubtitles' SDH result; Bob, with the
/// defaults, is.
#[tokio::test]
async fn a_search_follows_the_asker_s_preferences() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("preferences", 0).await;
        f.answers_search().await;
        let mut no_sdh = spoolframe_types::TrackPreferences::default();
        no_sdh.subtitles.sdh = SdhPreference::Avoid;
        f.store
            .set_track_preferences(alice().actor.principal, &no_sdh)
            .await
            .unwrap();
        let ids = |found: SubtitleSearch| -> Vec<String> {
            found.results.into_iter().map(|r| r.id).collect()
        };
        let alice_s = f
            .downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        assert!(!ids(alice_s).contains(&"opensubtitles:102".to_owned()));
        let bob_s = f
            .downloads
            .search(&film(), None, &bob().actor)
            .await
            .unwrap();
        assert!(ids(bob_s).contains(&"opensubtitles:102".to_owned()));
    })
    .await
}

#[test]
fn an_item_s_site_ids_are_read() {
    let ids = ["plex://movie/5d77", "imdb://tt0078748", "tmdb://348"]
        .map(spoolframe_types::ExternalId::from);
    assert_eq!(site_ids(&ids), (Some(78_748), Some(348)));
    assert_eq!(site_ids(&["imdb://ttx".into()]), (None, None));
}

/// A zip of `entries` (name, bytes), as SubDL sends a subtitle.
fn zipped(entries: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write;
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, bytes) in entries {
        zip.start_file(*name, options).unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn both(site: &MockServer) -> Settings {
    Settings {
        sites: vec![opensubtitles_at(site), subdl_at(site)],
        daily_limit_per_user: 0,
        daily_limit_per_peer: 0,
    }
}

/// With both on, one search asks both and lists what both found, each
/// named by its site: the hash match first, then the plain ones,
/// OpenSubtitles' rated and downloaded ones before SubDL's, which gives
/// neither, in its own order; OpenSubtitles' SDH one after them, as a
/// user with the default SDH preference wants.
#[tokio::test]
async fn both_sites_are_searched_and_their_results_are_one_list() {
    crate::catalog::scope::as_person(async move {
        let f = fixture_with("both", both).await;
        f.answers_search().await;
        f.subdl_answers_search().await;
        let found = f
            .downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let ids: Vec<&str> = found.results.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "opensubtitles:101",
                "subdl:3172974-3188291",
                "subdl:2978466-2972819",
                "subdl:504692-1185",
                "opensubtitles:102",
                "opensubtitles:103",
                "opensubtitles:104",
            ]
        );
        let subdl = &found.results[1];
        assert_eq!(subdl.source, "subdl");
        // SubDL says nothing of foreign parts: none of its is forced.
        assert_eq!(
            (
                subdl.downloads,
                subdl.rating,
                subdl.hash_match,
                subdl.forced
            ),
            (0, None, false, false)
        );
        assert_eq!(subdl.fps_milli, Some(23_976));
        assert_eq!(
            found.sources,
            [
                SubtitleSourceStatus {
                    source: "opensubtitles".into(),
                    state: SubtitleSourceState::Found { found: 4 },
                },
                SubtitleSourceStatus {
                    source: "subdl".into(),
                    state: SubtitleSourceState::Found { found: 3 },
                },
            ]
        );
        // Each site was asked once, SubDL with its key and the film's title
        // (it has no id), in SubDL's code.
        assert_eq!(f.site_calls("/api/v1/subtitles").await, 1);
        let asked = f.site.received_requests().await.unwrap();
        let subdl_asked = asked
            .iter()
            .find(|r| r.url.path() == "/subdl/api/v1/subtitles")
            .unwrap();
        let pairs: HashMap<_, _> = subdl_asked.url.query_pairs().into_owned().collect();
        assert_eq!(pairs["api_key"], "subdl-key");
        assert_eq!(pairs["film_name"], "Alien");
        assert_eq!(pairs["type"], "movie");
        assert_eq!(pairs["languages"], "EN");
        // Kept a day, as OpenSubtitles' are.
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        assert_eq!(f.site.received_requests().await.unwrap().len(), 2);
    })
    .await
}

/// One site down or out of quota leaves the other's results, and says
/// so; both down, the search fails with the first one's error.
#[tokio::test]
async fn one_site_failing_leaves_the_other_s_results() {
    crate::catalog::scope::as_person(async move {
        let f = fixture_with("one-down", both).await;
        f.answers_search().await;
        Mock::given(method("GET"))
            .and(path("/subdl/api/v1/subtitles"))
            .and(query_param("languages", "EN"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&f.site)
            .await;
        Mock::given(method("GET"))
            .and(path("/subdl/api/v1/subtitles"))
            .and(query_param("languages", "FR"))
            .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "status": false, "error": "Daily request limit exceeded",
            })))
            .mount(&f.site)
            .await;
        let found = f
            .downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        assert_eq!(found.results.len(), 4);
        assert!(found.results.iter().all(|r| r.source == "opensubtitles"));
        assert!(matches!(
            &found.sources[1],
            SubtitleSourceStatus { source, state: SubtitleSourceState::Failed { message } }
                if source == "subdl" && message.starts_with("SubDL cannot be reached")
        ));
        let french = f
            .downloads
            .search(&film(), Some("fr"), &alice().actor)
            .await
            .unwrap();
        assert_eq!(
            french.sources[1].state,
            SubtitleSourceState::QuotaExhausted { resets_at: None }
        );
        // A failure is not kept: the next search asks SubDL again.
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let subdl_calls = f
            .site
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/subdl/api/v1/subtitles")
            .count();
        assert_eq!(subdl_calls, 3);

        // Both down: the first site's error.
        let mut settings = both(&f.site);
        let SiteKind::OpenSubtitles(account) = &mut settings.sites[0].kind else {
            unreachable!()
        };
        account.api_url = crate::opensubtitles::tests::nothing_listens();
        f.downloads.configure(settings).await;
        assert!(matches!(
            f.downloads
                .search(&film(), Some("de"), &alice().actor)
                .await,
            Err(DownloadError::Site {
                site: Source::OpenSubtitles,
                error: SiteError::Unreachable(_)
            })
        ));
    })
    .await
}

/// A SubDL result is downloaded from SubDL: its zip opened, the CP-1251
/// SRT in it kept as UTF-8, a track titled "SubDL" at once, and synced,
/// as nothing SubDL has is matched by the file's hash.
#[tokio::test]
async fn a_subdl_download_comes_out_of_its_archive_and_is_synced() {
    crate::catalog::scope::as_person(async move {
        let f = fixture_with("subdl", both).await;
        f.answers_search().await;
        f.subdl_answers_search().await;
        let (cp1251, _, _) = encoding_rs::WINDOWS_1251.encode(RUSSIAN);
        f.subdl_serves(
            "/subtitle/3172974-3188291.zip",
            zipped(&[("Film.nfo", b"made by someone"), ("Film.2019.srt", &cp1251)]),
        )
        .await;
        let own = f.subtitles().await.len();
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let got = f
            .downloads
            .download(&film(), "subdl:3172974-3188291", &alice())
            .await
            .unwrap();
        assert_eq!(got.track as usize, own);
        assert_eq!(got.account_remaining, None);
        let download = got.subtitle.download.clone().unwrap();
        assert_eq!(download.source, "subdl");
        assert_eq!(download.release, "Film.2019.1080p.BluRay.x264-GRP");
        assert_eq!(got.subtitle.title.as_deref(), Some("SubDL"));
        let subtitles = f.subtitles().await;
        let SubtitleSource::External { path } = &subtitles[own].source else {
            panic!("not a file");
        };
        assert_eq!(
            std::str::from_utf8(&std::fs::read(path).unwrap()).unwrap(),
            RUSSIAN
        );
        let descriptor = f.prober.describe(&f.media).await.unwrap();
        let timings = f.timings.timings(&descriptor).await;
        assert_ne!(
            timings[got.track as usize].as_ref().unwrap().sync,
            SubtitleSync::Original
        );
        // The key went in a header; the file's URL has no query.
        let fetched = f
            .site
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.url.path() == "/subtitle/3172974-3188291.zip")
            .unwrap();
        assert_eq!(fetched.url.query(), None);
        assert_eq!(
            fetched.headers.get("x-api-key").unwrap().to_str().unwrap(),
            "subdl-key"
        );
        // Searched again, it is marked downloaded; the same id from the
        // other site is another result.
        let again = f
            .downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        assert!(
            again
                .results
                .iter()
                .any(|r| r.id == "subdl:3172974-3188291" && r.downloaded)
        );
        assert!(
            !again
                .results
                .iter()
                .any(|r| r.source == "opensubtitles" && r.downloaded)
        );
    })
    .await
}

/// An archive that climbs out of itself, or holds no subtitle, is not
/// kept, and nothing of it is written.
#[tokio::test]
async fn a_bad_subdl_archive_is_refused() {
    crate::catalog::scope::as_person(async move {
        let f = fixture_with("subdl-bad", both).await;
        f.answers_search().await;
        f.subdl_answers_search().await;
        f.subdl_serves(
            "/subtitle/3172974-3188291.zip",
            zipped(&[("../../../etc/cron.d/x.srt", RUSSIAN.as_bytes())]),
        )
        .await;
        f.subdl_serves(
            "/subtitle/2978466-2972819.zip",
            zipped(&[("Film.sub", b"{1}{2}Hello")]),
        )
        .await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        for result in ["subdl:3172974-3188291", "subdl:2978466-2972819"] {
            assert!(
                matches!(
                    f.downloads.download(&film(), result, &alice()).await,
                    Err(DownloadError::InvalidInput(_))
                ),
                "{result}"
            );
        }
        assert_eq!(std::fs::read_dir(f.downloads.dir()).unwrap().count(), 0);
        assert!(
            f.store
                .subtitle_downloads(&film())
                .await
                .unwrap()
                .is_empty()
        );
    })
    .await
}

/// SubDL alone: OpenSubtitles is never asked, nor the file hashed for it.
/// A result's id names its site: one of a site that is off, or of none,
/// is not downloaded.
#[tokio::test]
async fn subdl_alone_asks_only_subdl() {
    crate::catalog::scope::as_person(async move {
        let f = fixture_with("subdl-alone", |site| Settings {
            sites: vec![subdl_at(site)],
            daily_limit_per_user: 0,
            daily_limit_per_peer: 0,
        })
        .await;
        f.subdl_answers_search().await;
        let found = f
            .downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        assert_eq!(found.results.len(), 3);
        assert_eq!(f.site_calls("/api/v1/subtitles").await, 0);
        assert!(matches!(
            f.downloads
                .download(&film(), "opensubtitles:101", &alice())
                .await,
            Err(DownloadError::NotFound(_))
        ));
        for bad in ["101", "podnapisi:1", "subdl:"] {
            assert!(
                matches!(
                    f.downloads.download(&film(), bad, &alice()).await,
                    Err(DownloadError::InvalidInput(_))
                ),
                "{bad}"
            );
        }
    })
    .await
}

/// An episode is asked of SubDL by its show's id, as SubDL lists a
/// show's subtitles, with its numbers; of a season's pack, the episode's
/// file is the one kept.
#[tokio::test]
async fn an_episode_is_asked_of_subdl_by_its_show_and_taken_from_a_pack() {
    crate::catalog::scope::as_person(async move {
        let f = fixture_with("subdl-episode", |site| Settings {
            sites: vec![subdl_at(site)],
            daily_limit_per_user: 0,
            daily_limit_per_peer: 0,
        })
        .await;
        let show = MediaId::new(Namespace::Plex, MediaKind::Show, "10").unwrap();
        let episode = MediaId::new(Namespace::Plex, MediaKind::Episode, "15").unwrap();
        crate::test_support::write_episode(&f.media, "15");
        f.catalog.give_ids(&show, &["imdb://tt2193021"]);
        Mock::given(method("GET"))
            .and(path("/subdl/api/v1/subtitles"))
            .and(query_param("imdb_id", "tt2193021"))
            .and(query_param("type", "tv"))
            .and(query_param("season_number", "2"))
            .and(query_param("episode_number", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_string(SUBDL_SEARCH))
            .expect(1)
            .mount(&f.site)
            .await;
        let other = "1\r\n00:00:01,000 --> 00:00:02,000\r\nWrong episode\r\n";
        f.subdl_serves(
            "/subtitle/3172974-3188291.zip",
            zipped(&[
                ("Show.S02E02.srt", [other, other, other].concat().as_bytes()),
                ("Show.S02E01.srt", RUSSIAN.as_bytes()),
            ]),
        )
        .await;
        f.downloads
            .search(&episode, None, &alice().actor)
            .await
            .unwrap();
        f.downloads
            .download(&episode, "subdl:3172974-3188291", &alice())
            .await
            .unwrap();
        let kept: Vec<_> = std::fs::read_dir(f.downloads.dir())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(std::fs::read_to_string(&kept[0]).unwrap(), RUSSIAN);
    })
    .await
}

/// Turned off, live (out of the sources, or every site gone), a site's
/// downloads stay: the tracks, their source, and who may remove them.
#[tokio::test]
async fn downloads_stay_when_their_site_is_turned_off() {
    crate::catalog::scope::as_person(async move {
        let f = fixture_with("kept", both).await;
        f.answers_search().await;
        f.subdl_answers_search().await;
        f.serves(101, RUSSIAN.as_bytes().to_vec(), 5).await;
        f.subdl_serves(
            "/subtitle/3172974-3188291.zip",
            zipped(&[("Film.srt", RUSSIAN.as_bytes())]),
        )
        .await;
        let own = f.subtitles().await.len();
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        f.downloads
            .download(&film(), "opensubtitles:101", &alice())
            .await
            .unwrap();
        let subdl = f
            .downloads
            .download(&film(), "subdl:3172974-3188291", &alice())
            .await
            .unwrap();
        f.downloads
            .configure(Settings {
                sites: vec![opensubtitles_at(&f.site)],
                daily_limit_per_user: 0,
                daily_limit_per_peer: 0,
            })
            .await;
        f.downloads.configure(Settings::default()).await;

        assert_eq!(f.subtitles().await.len(), own + 2);
        let descriptor = f.prober.describe(&f.media).await.unwrap();
        let seen = f
            .downloads
            .downloads(&film(), &descriptor, &alice().actor)
            .await
            .unwrap();
        let sources: Vec<(&str, bool)> = seen[own..]
            .iter()
            .map(|d| {
                d.as_ref()
                    .map(|d| (d.source.as_str(), d.can_remove))
                    .unwrap()
            })
            .collect();
        assert_eq!(sources, [("opensubtitles", true), ("subdl", true)]);
        let id = subdl.subtitle.download.unwrap().id;
        f.downloads
            .remove(&film(), &id.as_str().into(), &alice().actor)
            .await
            .unwrap();
        assert_eq!(f.subtitles().await.len(), own + 1);
    })
    .await
}

/// A site's part of a search that failed says only how, as a failed
/// download does: what the site said stays in the log.
#[tokio::test]
async fn a_failed_site_s_own_words_are_not_sent_to_users() {
    crate::catalog::scope::as_person(async move {
        let f = fixture_with("redacted", both).await;
        f.answers_search().await;
        Mock::given(method("GET"))
            .and(path("/subdl/api/v1/subtitles"))
            .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "status": false, "error": "key of account 48151623 is suspended",
            })))
            .mount(&f.site)
            .await;
        let found = f
            .downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        assert_eq!(
            found.sources[1].state,
            SubtitleSourceState::Failed {
                message: "SubDL refused the server's request".into()
            }
        );
    })
    .await
}

/// One site's slow download does not hold up the other's: the quick one
/// ends while the slow one is still waiting for SubDL. Nothing is timed
/// against the wall clock, so a loaded machine can't fail it; SubDL's
/// answer is held long enough that it can only come after.
#[tokio::test]
async fn a_slow_download_from_one_site_does_not_hold_up_the_other() {
    crate::catalog::scope::as_person(async move {
        let f = fixture_with("apart", both).await;
        f.answers_search().await;
        f.subdl_answers_search().await;
        f.serves(101, RUSSIAN.as_bytes().to_vec(), 5).await;
        Mock::given(method("GET"))
            .and(path("/subtitle/3172974-3188291.zip"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(zipped(&[("Film.srt", RUSSIAN.as_bytes())]))
                    .set_delay(Duration::from_secs(120)),
            )
            .mount(&f.site)
            .await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let (id, alice) = (film(), alice());
        let slow = f.downloads.download(&id, "subdl:3172974-3188291", &alice);
        tokio::pin!(slow);
        // Bob asks only once Alice's download is at SubDL, waiting on it.
        let at_subdl = async {
            loop {
                let asked = f.site.received_requests().await.unwrap_or_default();
                if asked
                    .iter()
                    .any(|r| r.url.path() == "/subtitle/3172974-3188291.zip")
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::select! {
            done = &mut slow => panic!("SubDL's held answer came first: {done:?}"),
            () = at_subdl => {}
            () = tokio::time::sleep(Duration::from_secs(60)) => panic!("never reached SubDL"),
        }
        let bob = bob();
        let quick = f.downloads.download(&id, "opensubtitles:101", &bob);
        tokio::select! {
            biased;
            done = &mut slow => panic!("SubDL's held answer came first: {done:?}"),
            quick = quick => {
                quick.unwrap();
            }
        }
    })
    .await
}

/// An episode with ids of its own, searched on OpenSubtitles alone, does
/// not need its show's: they are not asked for. SubDL, which lists a
/// show's subtitles, does need them.
#[tokio::test]
async fn a_show_s_ids_are_asked_for_only_when_a_site_needs_them() {
    crate::catalog::scope::as_person(async move {
        let show = MediaId::new(Namespace::Plex, MediaKind::Show, "10").unwrap();
        let episode = MediaId::new(Namespace::Plex, MediaKind::Episode, "15").unwrap();
        let f = fixture("show-ids", 0).await;
        crate::test_support::write_episode(&f.media, "15");
        f.catalog.give_ids(&episode, &["imdb://tt2193022"]);
        Mock::given(method("GET"))
            .and(path("/api/v1/subtitles"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"data":[]}"#))
            .mount(&f.site)
            .await;
        f.catalog.take_calls(&show);
        f.downloads
            .search(&episode, None, &alice().actor)
            .await
            .unwrap();
        assert!(
            !f.catalog.take_calls(&show).contains(&"external_ids"),
            "OpenSubtitles alone, by the episode's own id"
        );
        f.downloads
            .configure(Settings {
                sites: vec![subdl_at(&f.site)],
                daily_limit_per_user: 0,
                daily_limit_per_peer: 0,
            })
            .await;
        Mock::given(method("GET"))
            .and(path("/subdl/api/v1/subtitles"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": false, "error": "can't find movie or tv",
            })))
            .mount(&f.site)
            .await;
        f.downloads
            .search(&episode, None, &alice().actor)
            .await
            .unwrap();
        assert!(f.catalog.take_calls(&show).contains(&"external_ids"));
    })
    .await
}

/// A pair is refused and counted as a server, never as a user of this
/// one's (P8-07); the device is still told `user`, which apps know.
#[test]
fn a_pair_is_held_to_its_own_limit_and_told_of_as_a_server() {
    let pair = By::pair(&PairAsker {
        server_id: "mzxw6ytbojtg633c".parse().unwrap(),
        name: "Bob's server".into(),
        subtitles: Default::default(),
    });
    let live = Live {
        daily_limit_per_user: 5,
        daily_limit_per_peer: 40,
        ..Live::default()
    };
    assert_eq!(pair.limit(&live), 40);
    assert!(pair.denied().contains("paired server"), "{}", pair.denied());
    assert_eq!(pair.quota_of(), QuotaOf::User);
    let user = By::elsewhere(bob().actor.principal, "Bob");
    assert_eq!(user.limit(&live), 5);
    assert!(user.denied().ends_with("for you"));
}

/// The files in the downloads directory, by name: what a download left.
fn kept_files(f: &Fixture) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(f.downloads.dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// `download`, run until the keeping reaches `hold`, then cancelled, as a
/// request is with its connection's close or its wait's end (Y8-03). The
/// download's future is dropped there, nothing of it awaited.
/// The timing news of `track` once its sync is done. The 60 s only
/// stops a test that would hang.
async fn synced(
    news: &mut tokio::sync::broadcast::Receiver<crate::subtitle_sync::TimingNews>,
    track: u32,
) -> spoolframe_types::SubtitleTiming {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let told = news.recv().await.expect("the timings are kept");
            if told.track == track && told.timing.sync != SubtitleSync::Syncing {
                return told.timing;
            }
        }
    })
    .await
    .expect("the sync ends")
}

async fn cancelled_at(f: &Fixture, hold: &crate::test_holds::Held, result: &str, who: &Asker) {
    hold.hold();
    let item = film();
    let mut download = Box::pin(f.downloads.download(&item, result, who));
    tokio::select! {
        biased;
        done = &mut download => panic!("done before the hold: {done:?}"),
        () = hold.until_at_it(1) => {}
    }
    drop(download);
}

/// Y8-03: a download cancelled as its file is being written, or once the
/// file is in place and before its row is, is kept all the same: the file,
/// its row and the day's count, the track attached; and no second file,
/// partial or whole, nor a second fetch, for the same result asked again.
#[tokio::test]
async fn a_download_cancelled_as_it_is_kept_is_kept_whole_and_counted() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("cancel-kept", 0).await;
        f.answers_search().await;
        f.serves(103, RUSSIAN.into(), 19).await;
        f.serves(101, RUSSIAN.into(), 18).await;
        let own = f.subtitles().await.len();
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let holds = f.downloads.holds.clone();
        for (n, (hold, result)) in [
            (&holds.writing, "opensubtitles:103"),
            (&holds.recording, "opensubtitles:101"),
        ]
        .into_iter()
        .enumerate()
        {
            cancelled_at(&f, hold, result, &alice()).await;
            hold.let_go();
            // Alice's again waits on her limit, which the keeping holds, then
            // finds the download kept: the same file, fetched once.
            let again = f
                .downloads
                .download(&film(), result, &alice())
                .await
                .unwrap();
            assert_eq!(again.track as usize, own + n, "{result}: attached");
            assert_eq!(f.site_calls("/api/v1/download").await, n + 1, "{result}");
            let rows = f.store.all_subtitle_downloads().await.unwrap();
            assert_eq!(rows.len(), n + 1, "{result}: recorded");
            assert_eq!(
                f.store
                    .subtitle_downloads_today(&alice().actor.principal.into())
                    .await
                    .unwrap()
                    .len(),
                n + 1,
                "{result}: counted"
            );
            let files = kept_files(&f);
            assert_eq!(files.len(), n + 1, "{result}: no file left over: {files:?}");
            assert!(
                files.iter().all(|name| !name.ends_with(".partial")),
                "{files:?}"
            );
        }
    })
    .await
}

/// Y8-03: a download's limit is held by its keeping, not its request: the
/// downloader's next, asked as the first is kept after its request was
/// cancelled, waits for it and is refused at the limit, where both taking
/// the day's last would pass it.
#[tokio::test]
async fn a_cancelled_download_s_limit_is_held_until_it_is_counted() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("cancel-limit", 1).await;
        f.answers_search().await;
        f.serves(103, RUSSIAN.into(), 19).await;
        f.serves(101, RUSSIAN.into(), 18).await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let holds = f.downloads.holds.clone();
        cancelled_at(&f, &holds.recording, "opensubtitles:103", &alice()).await;
        let (item, asker) = (film(), alice());
        let second = f.downloads.download(&item, "opensubtitles:101", &asker);
        tokio::pin!(second);
        // Waiting on Alice's limit, not answered.
        tokio::select! {
            biased;
            answered = &mut second => panic!("not held to the limit: {answered:?}"),
            () = std::future::ready(()) => {}
        }
        holds.recording.release();
        assert!(
            matches!(
                second.await,
                Err(DownloadError::QuotaExhausted {
                    whose: QuotaOf::User,
                    ..
                })
            ),
            "the kept download is the day's one"
        );
        assert_eq!(f.store.all_subtitle_downloads().await.unwrap().len(), 1);
        assert_eq!(f.site_calls("/api/v1/download").await, 1);
        assert_eq!(kept_files(&f).len(), 1);
    })
    .await
}

/// Y8-03: a keeping that outlasts its wait leaves no file, partial or
/// whole, and no row, and gives the limit back; the site spent the
/// download all the same, so it is the day's one (W1): the same result
/// asked again is refused at the limit, not fetched afresh. Paused time
/// once the keeping is held.
#[tokio::test]
async fn a_download_whose_keeping_outlasts_its_wait_leaves_no_file_and_counts_as_spent() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("cancel-late", 1).await;
        f.answers_search().await;
        f.serves(103, RUSSIAN.into(), 19).await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let holds = f.downloads.holds.clone();
        holds.recording.hold();
        let (item, asker) = (film(), alice());
        let download = f.downloads.download(&item, "opensubtitles:103", &asker);
        tokio::pin!(download);
        tokio::select! {
            biased;
            done = &mut download => panic!("done before the hold: {done:?}"),
            () = holds.recording.until_at_it(1) => {}
        }
        assert_eq!(kept_files(&f).len(), 1, "the file is in place");
        tokio::time::pause();
        tokio::time::advance(FINISH_WAIT + Duration::from_secs(1)).await;
        tokio::time::resume();
        // The keeping's wait is up: what it held is dropped, and the request
        // told.
        holds.recording.until_at_it(0).await;
        assert!(
            matches!(download.await, Err(DownloadError::Io(_))),
            "not kept in time"
        );
        assert!(kept_files(&f).is_empty(), "{:?}", kept_files(&f));
        assert!(f.store.all_subtitle_downloads().await.unwrap().is_empty());
        assert!(
            f.store
                .subtitle_downloads_today(&alice().actor.principal.into())
                .await
                .unwrap()
                .is_empty(),
            "no row counts it"
        );
        // The limit given back, and the hold off: asked again, it is refused,
        // as the site's spent one is the day's.
        holds.recording.let_go();
        assert!(matches!(
            f.downloads
                .download(&film(), "opensubtitles:103", &alice())
                .await,
            Err(DownloadError::QuotaExhausted {
                whose: QuotaOf::User,
                ..
            })
        ));
        assert_eq!(f.site_calls("/api/v1/download").await, 1);
        assert!(kept_files(&f).is_empty());
    })
    .await
}

/// The review of Y8-03: a keeping whose wait is up as its row's commit is
/// in flight keeps the file if the row landed: the row decides, where the
/// error path removed a file the record named.
#[tokio::test]
async fn a_keeping_whose_wait_ends_with_the_row_written_keeps_the_file() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("cancel-recorded", 1).await;
        f.answers_search().await;
        f.serves(103, RUSSIAN.into(), 19).await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let holds = f.downloads.holds.clone();
        holds.recorded.hold();
        let (item, asker) = (film(), alice());
        let download = f.downloads.download(&item, "opensubtitles:103", &asker);
        tokio::pin!(download);
        tokio::select! {
            biased;
            done = &mut download => panic!("done before the hold: {done:?}"),
            () = holds.recorded.until_at_it(1) => {}
        }
        tokio::time::pause();
        tokio::time::advance(FINISH_WAIT + Duration::from_secs(1)).await;
        tokio::time::resume();
        holds.recorded.until_at_it(0).await;
        download.await.expect("the row landed: kept");
        assert_eq!(kept_files(&f).len(), 1);
        assert_eq!(f.store.all_subtitle_downloads().await.unwrap().len(), 1);
        assert_eq!(f.site_calls("/api/v1/download").await, 1);
    })
    .await
}

/// A keeping whose wait is up as its row's commit is in flight, with the
/// row unreadable after, does not know whether the row landed: the
/// download is told failed, and the file stays for the next start to give
/// its media file or remove, where it was removed with the row it may
/// have named.
#[tokio::test]
async fn a_keeping_whose_row_cannot_be_read_after_its_wait_keeps_the_file() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("cancel-unknown", 1).await;
        f.answers_search().await;
        f.serves(103, RUSSIAN.into(), 19).await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let holds = f.downloads.holds.clone();
        holds.recorded.hold();
        let (item, asker) = (film(), alice());
        let download = f.downloads.download(&item, "opensubtitles:103", &asker);
        tokio::pin!(download);
        tokio::select! {
            biased;
            done = &mut download => panic!("done before the hold: {done:?}"),
            () = holds.recorded.until_at_it(1) => {}
        }
        f.store.lose_subtitle_downloads().await;
        tokio::time::pause();
        tokio::time::advance(FINISH_WAIT + Duration::from_secs(1)).await;
        tokio::time::resume();
        holds.recorded.until_at_it(0).await;
        assert!(
            matches!(download.await, Err(DownloadError::Io(_))),
            "not known to be kept"
        );
        assert_eq!(kept_files(&f).len(), 1, "the file may be a record's");
    })
    .await
}

/// A paired server, as its users download.
fn pair_of(server_id: &str) -> PairAsker {
    PairAsker {
        server_id: server_id.parse().unwrap(),
        name: format!("{server_id}'s server"),
        subtitles: Default::default(),
    }
}

impl Fixture {
    /// Grants file `file_id`, the account then having `remaining`
    /// downloads, and sends its file only after a minute: a download
    /// cancelled meanwhile was spent at the site.
    async fn grants_and_stalls(&self, file_id: u64, remaining: i64) {
        Mock::given(method("POST"))
            .and(path("/api/v1/download"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({ "file_id": file_id }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "link": format!("{}/files/{file_id}", self.site.uri()),
                "requests": 20 - remaining,
                "remaining": remaining,
                "reset_time_utc": "2030-01-01T00:00:00.000Z"
            })))
            .mount(&self.site)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/files/{file_id}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(RUSSIAN)
                    .set_delay(Duration::from_secs(60)),
            )
            .mount(&self.site)
            .await;
    }
}

/// `pair`'s download of `result`, run until the site was asked at `to`
/// once more, then cancelled, its future dropped, as a pair's request is
/// with its connection's close.
async fn pair_cancelled_once_asked(f: &Fixture, result: &str, pair: &PairAsker, to: &str) {
    let asked = f.site_calls(to).await;
    let item = film();
    let mut download = Box::pin(f.downloads.download_for_pair(&item, result, pair));
    tokio::select! {
        biased;
        done = &mut download => panic!("done before the site was asked: {done:?}"),
        () = async {
            while f.site_calls(to).await <= asked {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        } => {}
    }
    drop(download);
}

/// The review of Z8-05 (W1): a pair's download is counted against its day
/// as the site grants it, not as it is kept: one cancelled as its file is
/// fetched, which the site spent, takes the last of a limit of two after
/// one kept, which is counted once, and the pair's next is refused. A
/// user here still downloads.
#[tokio::test]
async fn a_pair_s_download_counts_against_its_day_once_the_site_grants_it() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("pair-granted", 2).await;
        f.answers_search().await;
        f.serves(103, RUSSIAN.into(), 19).await;
        f.grants_and_stalls(101, 18).await;
        f.serves(102, RUSSIAN.into(), 17).await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let pair = pair_of("mzxw6ytbojtg633c");
        f.downloads
            .download_for_pair(&film(), "opensubtitles:103", &pair)
            .await
            .unwrap();
        pair_cancelled_once_asked(&f, "opensubtitles:101", &pair, "/files/101").await;
        assert!(
            matches!(
                f.downloads
                    .download_for_pair(&film(), "opensubtitles:102", &pair)
                    .await,
                Err(DownloadError::QuotaExhausted {
                    whose: QuotaOf::User,
                    site: None,
                    ..
                })
            ),
            "the granted one is the day's second"
        );
        assert_eq!(f.site_calls("/api/v1/download").await, 2);
        f.downloads
            .download(&film(), "opensubtitles:102", &alice())
            .await
            .unwrap();
    })
    .await
}

impl Fixture {
    /// Answers the download of file `file_id` only after a minute: a
    /// request cancelled meanwhile may have been spent, and nothing says.
    async fn stalls_grant(&self, file_id: u64) {
        Mock::given(method("POST"))
            .and(path("/api/v1/download"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({ "file_id": file_id }),
            ))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(60)))
            .mount(&self.site)
            .await;
    }
}

/// The review of Z8-05 (S4, W2): five downloads of a pair's cancelled as
/// the site is asked, with nothing said of the account, keep that pair's
/// next back, asked through the download itself; another pair's, and a
/// user's here, are not kept back by them.
#[tokio::test]
async fn five_grants_a_pair_cancelled_keep_that_pair_back_alone() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("pair-uncertain", 0).await;
        f.answers_search().await;
        f.stalls_grant(104).await;
        f.serves(101, RUSSIAN.into(), 19).await;
        f.serves(102, RUSSIAN.into(), 18).await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let hostile = pair_of("mzxw6ytbojtg633c");
        for _ in 0..KEPT_FOR_OWN_USERS {
            pair_cancelled_once_asked(&f, "opensubtitles:104", &hostile, "/api/v1/download").await;
        }
        assert!(
            matches!(
                f.downloads
                    .download_for_pair(&film(), "opensubtitles:101", &hostile)
                    .await,
                Err(DownloadError::QuotaExhausted {
                    whose: QuotaOf::User,
                    site: None,
                    ..
                })
            ),
            "kept back"
        );
        assert_eq!(f.site_calls("/api/v1/download").await, 5, "not asked");
        f.downloads
            .download_for_pair(&film(), "opensubtitles:101", &pair_of("nbswy3dpeb3w64tm"))
            .await
            .expect("another pair's is its own");
        f.downloads
            .download(&film(), "opensubtitles:102", &alice())
            .await
            .expect("a user's here is not kept back");
    })
    .await
}

/// W2: what the site says of the account counts the downloads asked of it
/// before, those whose answers never came among them: they are no longer
/// counted apart once it says, where they were taken off its remaining a
/// second time. With 12 of 20 left and 10 kept for this server's users,
/// four cancelled before do not keep a pair's next back.
#[tokio::test]
async fn what_the_site_says_counts_the_downloads_whose_answers_never_came() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("pair-said", 0).await;
        f.answers_search().await;
        f.stalls_grant(104).await;
        f.serves(101, RUSSIAN.into(), 12).await;
        f.serves(102, RUSSIAN.into(), 11).await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let pair = pair_of("mzxw6ytbojtg633c");
        for _ in 0..4 {
            pair_cancelled_once_asked(&f, "opensubtitles:104", &pair, "/api/v1/download").await;
        }
        f.downloads
            .download(&film(), "opensubtitles:101", &alice())
            .await
            .unwrap();
        f.downloads
            .download_for_pair(&film(), "opensubtitles:102", &pair)
            .await
            .expect("12 left, as the site said after the four");
    })
    .await
}

/// W2: a download the site failed on (a 500, a timeout) may have been
/// processed: it is uncertain as one cancelled is, and five keep the pair
/// back.
#[tokio::test]
async fn a_grant_the_site_failed_on_is_uncertain() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("pair-failed", 0).await;
        f.answers_search().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/download"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({ "file_id": 104 }),
            ))
            .respond_with(ResponseTemplate::new(503))
            .mount(&f.site)
            .await;
        f.serves(101, RUSSIAN.into(), 19).await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let pair = pair_of("mzxw6ytbojtg633c");
        for _ in 0..KEPT_FOR_OWN_USERS {
            assert!(matches!(
                f.downloads
                    .download_for_pair(&film(), "opensubtitles:104", &pair)
                    .await,
                Err(DownloadError::Site { .. })
            ));
        }
        assert!(matches!(
            f.downloads
                .download_for_pair(&film(), "opensubtitles:101", &pair)
                .await,
            Err(DownloadError::QuotaExhausted {
                whose: QuotaOf::User,
                site: None,
                ..
            })
        ));
    })
    .await
}

/// The admin's usage counts what the daily limit counts: a download the
/// site spent that is not kept yet, a user's or a pair's, is among the
/// day's, where the usage showed one more left than the limit allowed.
#[tokio::test]
async fn the_usage_counts_a_download_spent_and_not_kept_as_the_limit_does() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("usage-spent", 2).await;
        f.answers_search().await;
        f.serves(103, RUSSIAN.into(), 19).await;
        f.grants_and_stalls(101, 18).await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let holds = f.downloads.holds.clone();
        cancelled_at(&f, &holds.recording, "opensubtitles:103", &alice()).await;
        let pair = pair_of("mzxw6ytbojtg633c");
        pair_cancelled_once_asked(&f, "opensubtitles:101", &pair, "/files/101").await;
        let usage = f.downloads.usage().await.unwrap();
        let users: Vec<_> = usage
            .users
            .iter()
            .map(|u| (u.principal.clone(), u.downloads, u.remaining))
            .collect();
        assert_eq!(
            users,
            [(alice().actor.principal.to_string(), 1, Some(1))],
            "Alice's, as its file is kept"
        );
        assert_eq!(
            usage
                .pairs
                .iter()
                .map(|p| (p.server_id.as_str(), p.downloads, p.remaining))
                .collect::<Vec<_>>(),
            [("mzxw6ytbojtg633c", 1, Some(1))],
            "the pair's, granted and cancelled"
        );
        holds.recording.let_go();
    })
    .await
}

/// A pair's download of a result kept already counts under the pair, as
/// its server counts it under its user, which cannot tell it from a new
/// one; no site is asked, and the site's count is not one more. A user's
/// here is not counted, as before.
#[tokio::test]
async fn a_pair_s_download_of_a_kept_result_counts_under_it_as_its_server_counts_it() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("pair-again", 2).await;
        f.answers_search().await;
        f.serves(103, RUSSIAN.into(), 19).await;
        f.serves(101, RUSSIAN.into(), 18).await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let pair = pair_of("mzxw6ytbojtg633c");
        let first = f
            .downloads
            .download_for_pair(&film(), "opensubtitles:103", &pair)
            .await
            .unwrap();
        assert_eq!(first.user_remaining, Some(1));
        let again = f
            .downloads
            .download_for_pair(&film(), "opensubtitles:103", &pair)
            .await
            .unwrap();
        assert_eq!(again.user_remaining, Some(0), "counted again");
        assert!(matches!(
            f.downloads
                .download_for_pair(&film(), "opensubtitles:101", &pair)
                .await,
            Err(DownloadError::QuotaExhausted {
                whose: QuotaOf::User,
                site: None,
                ..
            })
        ));
        assert_eq!(f.site_calls("/api/v1/download").await, 1, "asked once");
        let usage = f.downloads.usage().await.unwrap();
        assert_eq!(usage.sites[0].downloads, 1, "the site's one");
        assert_eq!(usage.pairs[0].downloads, 2);
        f.downloads
            .download(&film(), "opensubtitles:103", &alice())
            .await
            .unwrap();
        assert!(
            f.store
                .subtitle_downloads_today(&alice().actor.principal.into())
                .await
                .unwrap()
                .is_empty(),
            "a user's of a kept one is not counted"
        );
    })
    .await
}

/// A download counted and kept is its track though the media file's
/// downloads cannot be read once it is kept: nothing is read then, the
/// file given them as the row's transaction read them, where the download
/// failed with its file and its count kept.
#[tokio::test]
async fn a_kept_download_whose_downloads_cannot_be_read_again_is_its_track_all_the_same() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("attach-failed", 0).await;
        f.answers_search().await;
        f.serves(103, RUSSIAN.into(), 19).await;
        f.serves(101, RUSSIAN.into(), 18).await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let own = f.subtitles().await.len();
        f.downloads
            .download(&film(), "opensubtitles:101", &alice())
            .await
            .unwrap();
        let holds = f.downloads.holds.clone();
        holds.recorded.hold();
        let (item, asker) = (film(), alice());
        let download = f.downloads.download(&item, "opensubtitles:103", &asker);
        tokio::pin!(download);
        tokio::select! {
            biased;
            done = &mut download => panic!("done before the hold: {done:?}"),
            () = holds.recorded.until_at_it(1) => {}
        }
        f.store.lose_subtitle_downloads().await;
        holds.recorded.let_go();
        let got = download.await.expect("kept and counted: not failed");
        assert_eq!(got.track as usize, own + 1, "after the one before");
        assert_eq!(f.subtitles().await.len(), own + 2, "both are tracks");
    })
    .await
}

/// A media file is given its downloads one write's at a time, each as the
/// write read them: two kept at once, Alice's from one site and Bob's from
/// the other, are never at the end of their keeping together, so neither
/// list given leaves out the other's track; both are tracks. Where each
/// was given a list read apart from its write, the one given last could
/// be the one read first.
#[tokio::test]
async fn two_downloads_kept_at_once_are_both_the_file_s_tracks() {
    crate::catalog::scope::as_person(async move {
        let f = fixture_with("kept-at-once", both).await;
        f.answers_search().await;
        f.subdl_answers_search().await;
        f.serves(103, RUSSIAN.into(), 19).await;
        let (cp1251, _, _) = encoding_rs::WINDOWS_1251.encode(RUSSIAN);
        f.subdl_serves(
            "/subtitle/3172974-3188291.zip",
            zipped(&[("Film.2019.srt", &cp1251)]),
        )
        .await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let own = f.subtitles().await.len();
        let holds = f.downloads.holds.clone();
        holds.recorded.hold();
        let (item, alice, bob) = (film(), alice(), bob());
        let watching = async {
            holds.recorded.until_at_it(1).await;
            // The other waits on the file, not at the end of its keeping.
            assert!(
                tokio::time::timeout(Duration::from_millis(500), holds.recorded.until_at_it(2))
                    .await
                    .is_err(),
                "both kept and not yet given at once"
            );
            holds.recorded.let_go();
        };
        let (a, b, ()) = tokio::join!(
            f.downloads.download(&item, "opensubtitles:103", &alice),
            f.downloads.download(&item, "subdl:3172974-3188291", &bob),
            watching,
        );
        a.unwrap();
        b.unwrap();
        assert_eq!(f.store.all_subtitle_downloads().await.unwrap().len(), 2);
        assert_eq!(f.subtitles().await.len(), own + 2, "both are tracks");
    })
    .await
}

/// The film downloaded by Alice as `opensubtitles:103`, then moved to a
/// library hidden from her: the fixture and the download's id.
async fn hidden_after_download(test: &str) -> (Fixture, String, LibraryId) {
    let f = fixture(test, 0).await;
    f.answers_search().await;
    f.serves(103, RUSSIAN.as_bytes().to_vec(), 19).await;
    f.downloads
        .search(&film(), None, &alice().actor)
        .await
        .unwrap();
    let got = f
        .downloads
        .download(&film(), "opensubtitles:103", &alice())
        .await
        .unwrap();
    let library = crate::test_support::music_library().id;
    f.catalog.move_to(&film(), library.clone());
    (f, got.subtitle.download.unwrap().id, library)
}

/// A search kept from before the item's library was hidden from its
/// person is not served to them: its release names are the item's.
#[tokio::test]
async fn a_kept_search_of_a_hidden_item_is_not_served() {
    crate::catalog::scope::as_person(async move {
        let (f, _, hidden) = hidden_after_download("hidden-search").await;
        let searched = crate::catalog::scope::within(
            [hidden].into(),
            f.downloads.search(&film(), None, &alice().actor),
        )
        .await;
        assert!(
            matches!(
                searched,
                Err(DownloadError::Catalog(CatalogError::NotServed(_)))
            ),
            "{searched:?}"
        );
    })
    .await
}

/// A download kept already is not handed to a person the item's library
/// is hidden from.
#[tokio::test]
async fn a_kept_download_of_a_hidden_item_is_not_served() {
    crate::catalog::scope::as_person(async move {
        let (f, _, hidden) = hidden_after_download("hidden-download").await;
        let got = crate::catalog::scope::within(
            [hidden].into(),
            f.downloads.download(&film(), "opensubtitles:103", &bob()),
        )
        .await;
        assert!(
            matches!(got, Err(DownloadError::Catalog(CatalogError::NotServed(_)))),
            "{got:?}"
        );
    })
    .await
}

/// Its downloader no longer sees the item: the download, everyone's
/// track, is not theirs to remove.
#[tokio::test]
async fn a_download_of_a_hidden_item_is_not_removed_by_its_downloader() {
    crate::catalog::scope::as_person(async move {
        let (f, download, hidden) = hidden_after_download("hidden-remove").await;
        let _ = crate::catalog::scope::within(
            [hidden].into(),
            f.downloads
                .remove(&film(), &download.as_str().into(), &alice().actor),
        )
        .await;
        assert_eq!(f.store.all_subtitle_downloads().await.unwrap().len(), 1);
    })
    .await
}

/// A restart removes only what the server writes in its downloads
/// directory: a file of the operator's there stays.
#[tokio::test]
async fn a_restart_leaves_files_it_did_not_write() {
    let f = fixture("restore-foreign", 0).await;
    let theirs = f.downloads.dir().join("notes.txt");
    std::fs::write(&theirs, b"the operator's").unwrap();
    f.downloads.restore().await.unwrap();
    assert!(theirs.exists());
}

/// Alice's download of `opensubtitles:101`, its file then lost, as a
/// backup restored without the downloads leaves it; and the server
/// started again on that, its downloads restored.
async fn restarted_without_the_file(test: &str) -> (Fixture, SubtitleDownloads, Arc<Prober>) {
    let f = fixture(test, 0).await;
    f.answers_search().await;
    f.serves(101, RUSSIAN.as_bytes().to_vec(), 5).await;
    f.downloads
        .search(&film(), None, &alice().actor)
        .await
        .unwrap();
    f.downloads
        .download(&film(), "opensubtitles:101", &alice())
        .await
        .unwrap();
    for entry in std::fs::read_dir(f.downloads.dir()).unwrap() {
        std::fs::remove_file(entry.unwrap().path()).unwrap();
    }
    let prober = Arc::new(Prober::new(
        Tool::unconfined(fake_ffprobe(f._tmp.path(), "mkv-forced-subs.json")),
        Duration::from_secs(10),
    ));
    let restarted = SubtitleDownloads::new(
        f.store.clone(),
        f.catalog.clone(),
        prober.clone(),
        f.timings.clone(),
        f.downloads.dir().to_owned(),
        settings(&f.site, 0),
    )
    .unwrap();
    restarted.restore().await.unwrap();
    (f, restarted, prober)
}

/// A download whose file is gone is not a track after a restart: playing
/// it could not open it.
#[tokio::test]
async fn a_download_whose_file_is_gone_is_not_restored_as_a_track() {
    crate::catalog::scope::as_person(async move {
        let (f, _restarted, prober) = restarted_without_the_file("restore-lost").await;
        let own = f.subtitles().await.len() - 1;
        assert_eq!(
            prober.describe(&f.media).await.unwrap().subtitles.len(),
            own
        );
    })
    .await
}

/// A download whose file is gone is downloaded again when asked for, not
/// answered with the lost one.
#[tokio::test]
async fn a_download_whose_file_is_gone_is_downloaded_again() {
    crate::catalog::scope::as_person(async move {
        let (f, restarted, _) = restarted_without_the_file("restore-again").await;
        restarted
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let _ = restarted
            .download(&film(), "opensubtitles:101", &alice())
            .await;
        assert_eq!(f.site_calls("/api/v1/download").await, 2);
    })
    .await
}

/// Review of 0.21.3: the downloads' volume not mounted at a start, its
/// mount point an empty directory: every file is missing. Their records
/// are kept, not given as tracks, so nothing is lost when the volume is
/// back.
#[tokio::test]
async fn a_start_with_every_file_missing_forgets_nothing() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("restore-unmounted", 0).await;
        f.answers_search().await;
        f.serves(101, RUSSIAN.as_bytes().to_vec(), 5).await;
        f.serves(103, RUSSIAN.as_bytes().to_vec(), 19).await;
        let own = f.subtitles().await.len();
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        for result in ["opensubtitles:101", "opensubtitles:103"] {
            f.downloads
                .download(&film(), result, &alice())
                .await
                .unwrap();
        }
        let mounted = f.downloads.dir().with_extension("mounted");
        std::fs::rename(f.downloads.dir(), &mounted).unwrap();
        let prober = Arc::new(Prober::new(
            Tool::unconfined(fake_ffprobe(f._tmp.path(), "mkv-forced-subs.json")),
            Duration::from_secs(10),
        ));
        let restarted = SubtitleDownloads::new(
            f.store.clone(),
            f.catalog.clone(),
            prober.clone(),
            f.timings.clone(),
            f.downloads.dir().to_owned(),
            settings(&f.site, 0),
        )
        .unwrap();
        assert_eq!(restarted.restore().await.unwrap(), 0);
        assert_eq!(f.store.all_subtitle_downloads().await.unwrap().len(), 2);
        assert_eq!(
            prober.describe(&f.media).await.unwrap().subtitles.len(),
            own
        );
        // The volume back: both are tracks again, their files kept.
        std::fs::remove_dir(f.downloads.dir()).unwrap();
        std::fs::rename(&mounted, f.downloads.dir()).unwrap();
        assert_eq!(restarted.restore().await.unwrap(), 2);
        assert_eq!(
            prober.describe(&f.media).await.unwrap().subtitles.len(),
            own + 2
        );
    })
    .await
}

/// Review of 0.21.3: a start removes only files named as the server
/// names a download, a UUIDv4: a file an operator named by its MD5 (32
/// hex digits too) stays.
#[tokio::test]
async fn a_restart_leaves_a_checksum_named_subtitle() {
    let f = fixture("restore-checksum", 0).await;
    let theirs = f
        .downloads
        .dir()
        .join("d41d8cd98f00b204e9800998ecf8427e.srt");
    std::fs::write(&theirs, b"the operator's").unwrap();
    let stray = f
        .downloads
        .dir()
        .join(format!("{}.srt", uuid::Uuid::new_v4().simple()));
    std::fs::write(&stray, b"cut short").unwrap();
    f.downloads.restore().await.unwrap();
    assert!(theirs.exists());
    assert!(!stray.exists());
}

/// Review of 0.21.3: an item gone from the catalog no longer keeps an
/// admin from removing its download (the admin API runs in no person's
/// scope).
#[tokio::test]
async fn an_admin_removes_a_download_of_an_item_gone_from_the_catalog() {
    crate::catalog::scope::as_person(async move {
        let (f, download, _) = hidden_after_download("gone-admin-remove").await;
        f.catalog.remove(&film());
        f.downloads
            .remove(&film(), &download.as_str().into(), &root().actor)
            .await
            .unwrap();
        assert!(f.store.all_subtitle_downloads().await.unwrap().is_empty());
    })
    .await
}

/// Review of 0.21.3: its downloader, with some source hidden from them,
/// removes a download of an item the whole catalog no longer has: hidden
/// from nobody.
#[tokio::test]
async fn a_downloader_removes_a_download_of_an_item_gone_from_the_catalog() {
    crate::catalog::scope::as_person(async move {
        let (f, download, _) = hidden_after_download("gone-own-remove").await;
        f.catalog.remove(&film());
        let other: LibraryId = "plex:99".parse().unwrap();
        crate::catalog::scope::within(
            [other].into(),
            f.downloads
                .remove(&film(), &download.as_str().into(), &alice().actor),
        )
        .await
        .unwrap();
        assert!(f.store.all_subtitle_downloads().await.unwrap().is_empty());
    })
    .await
}

/// A backup restored without its downloads: every row's file is missing,
/// so the start holds the rows ([`a_start_with_every_file_missing_forgets_nothing`]).
/// Asked for again, a held download is downloaded again, its row replaced
/// by the new one, not answered with the file that is gone.
#[tokio::test]
async fn a_held_download_whose_file_is_missing_is_downloaded_again() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("restore-held-again", 0).await;
        f.answers_search().await;
        f.serves(101, RUSSIAN.as_bytes().to_vec(), 5).await;
        f.serves(103, RUSSIAN.as_bytes().to_vec(), 19).await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        for result in ["opensubtitles:101", "opensubtitles:103"] {
            f.downloads
                .download(&film(), result, &alice())
                .await
                .unwrap();
        }
        for entry in std::fs::read_dir(f.downloads.dir()).unwrap() {
            std::fs::remove_file(entry.unwrap().path()).unwrap();
        }
        let restarted = SubtitleDownloads::new(
            f.store.clone(),
            f.catalog.clone(),
            f.prober.clone(),
            f.timings.clone(),
            f.downloads.dir().to_owned(),
            settings(&f.site, 0),
        )
        .unwrap();
        assert_eq!(restarted.restore().await.unwrap(), 0);
        assert_eq!(f.store.all_subtitle_downloads().await.unwrap().len(), 2);
        restarted
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        restarted
            .download(&film(), "opensubtitles:101", &alice())
            .await
            .unwrap();
        assert_eq!(f.site_calls("/api/v1/download").await, 3);
        let rows = f.store.all_subtitle_downloads().await.unwrap();
        assert_eq!(rows.len(), 2, "{rows:?}");
        let again = rows.iter().find(|r| r.file_id == "101").unwrap();
        assert!(file_of(restarted.dir(), again).exists());
    })
    .await
}

/// Review of 0.21.3: one download, its volume not mounted at a start.
/// Its row is held, not forgotten, so the start after the volume is
/// back neither sweeps its file nor loses its track.
#[tokio::test]
async fn a_single_download_survives_a_start_without_its_volume() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("restore-unmounted-one", 0).await;
        f.answers_search().await;
        f.serves(101, RUSSIAN.as_bytes().to_vec(), 5).await;
        let own = f.subtitles().await.len();
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        f.downloads
            .download(&film(), "opensubtitles:101", &alice())
            .await
            .unwrap();
        let mounted = f.downloads.dir().with_extension("mounted");
        std::fs::rename(f.downloads.dir(), &mounted).unwrap();
        let prober = Arc::new(Prober::new(
            Tool::unconfined(fake_ffprobe(f._tmp.path(), "mkv-forced-subs.json")),
            Duration::from_secs(10),
        ));
        let restarted = SubtitleDownloads::new(
            f.store.clone(),
            f.catalog.clone(),
            prober.clone(),
            f.timings.clone(),
            f.downloads.dir().to_owned(),
            settings(&f.site, 0),
        )
        .unwrap();
        assert_eq!(restarted.restore().await.unwrap(), 0);
        assert_eq!(f.store.all_subtitle_downloads().await.unwrap().len(), 1);
        std::fs::remove_dir(f.downloads.dir()).unwrap();
        std::fs::rename(&mounted, f.downloads.dir()).unwrap();
        assert_eq!(restarted.restore().await.unwrap(), 1);
        assert_eq!(std::fs::read_dir(f.downloads.dir()).unwrap().count(), 1);
        assert_eq!(
            prober.describe(&f.media).await.unwrap().subtitles.len(),
            own + 1
        );
    })
    .await
}

/// Two downloads of the film, both files gone (a backup restored
/// without them), the server started again on that: both rows held.
async fn two_held(test: &str) -> (Fixture, SubtitleDownloads, Arc<Prober>, usize) {
    let f = fixture(test, 0).await;
    f.answers_search().await;
    f.serves(101, RUSSIAN.as_bytes().to_vec(), 5).await;
    f.serves(103, RUSSIAN.as_bytes().to_vec(), 19).await;
    let own = f.subtitles().await.len();
    f.downloads
        .search(&film(), None, &alice().actor)
        .await
        .unwrap();
    for result in ["opensubtitles:101", "opensubtitles:103"] {
        f.downloads
            .download(&film(), result, &alice())
            .await
            .unwrap();
    }
    for entry in std::fs::read_dir(f.downloads.dir()).unwrap() {
        std::fs::remove_file(entry.unwrap().path()).unwrap();
    }
    let prober = Arc::new(Prober::new(
        Tool::unconfined(fake_ffprobe(f._tmp.path(), "mkv-forced-subs.json")),
        Duration::from_secs(10),
    ));
    let restarted = SubtitleDownloads::new(
        f.store.clone(),
        f.catalog.clone(),
        prober.clone(),
        f.timings.clone(),
        f.downloads.dir().to_owned(),
        settings(&f.site, 0),
    )
    .unwrap();
    assert_eq!(restarted.restore().await.unwrap(), 0);
    (f, restarted, prober, own)
}

/// Review of 0.21.3: a held download, its file gone, is not offered as
/// downloaded, so the web UI's Download button downloads it again.
#[tokio::test]
async fn a_held_download_is_not_offered_as_downloaded() {
    crate::catalog::scope::as_person(async move {
        let (_f, restarted, _, _) = two_held("held-not-downloaded").await;
        let found = restarted
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let held: Vec<_> = found
            .results
            .iter()
            .filter(|r| ["opensubtitles:101", "opensubtitles:103"].contains(&r.id.as_str()))
            .collect();
        assert_eq!(held.len(), 2);
        assert!(held.iter().all(|r| !r.downloaded), "{held:?}");
    })
    .await
}

/// Review of 0.21.3: downloading one held download again gives the film
/// that one track, not its held sibling whose file is still gone.
#[tokio::test]
async fn replacing_a_held_download_gives_no_track_of_its_held_sibling() {
    crate::catalog::scope::as_person(async move {
        let (f, restarted, prober, own) = two_held("held-sibling").await;
        restarted
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        restarted
            .download(&film(), "opensubtitles:101", &alice())
            .await
            .unwrap();
        assert_eq!(
            prober.describe(&f.media).await.unwrap().subtitles.len(),
            own + 1
        );
    })
    .await
}

/// Two downloads of the film, their volume then not mounted (moved to
/// the path returned) and the server started again on that: both rows
/// held, the downloads directory an empty one `new` made.
async fn two_unmounted(test: &str) -> (Fixture, Arc<Prober>, usize, PathBuf) {
    let f = fixture(test, 0).await;
    f.answers_search().await;
    f.serves(101, RUSSIAN.as_bytes().to_vec(), 5).await;
    f.serves(103, RUSSIAN.as_bytes().to_vec(), 19).await;
    let own = f.subtitles().await.len();
    f.downloads
        .search(&film(), None, &alice().actor)
        .await
        .unwrap();
    for result in ["opensubtitles:101", "opensubtitles:103"] {
        f.downloads
            .download(&film(), result, &alice())
            .await
            .unwrap();
    }
    let mounted = f.downloads.dir().with_extension("mounted");
    std::fs::rename(f.downloads.dir(), &mounted).unwrap();
    let prober = Arc::new(Prober::new(
        Tool::unconfined(fake_ffprobe(f._tmp.path(), "mkv-forced-subs.json")),
        Duration::from_secs(10),
    ));
    (f, prober, own, mounted)
}

fn started(f: &Fixture, prober: &Arc<Prober>) -> SubtitleDownloads {
    SubtitleDownloads::new(
        f.store.clone(),
        f.catalog.clone(),
        prober.clone(),
        f.timings.clone(),
        f.downloads.dir().to_owned(),
        settings(&f.site, 0),
    )
    .unwrap()
}

/// Review of 0.21.3: a held download downloaded again while its volume
/// is not mounted. The original is not lost once the volume is back:
/// the new file keeps the original's name, which the row still names.
#[tokio::test]
async fn downloading_a_held_one_again_while_unmounted_loses_nothing() {
    crate::catalog::scope::as_person(async move {
        let (f, prober, _, mounted) = two_unmounted("held-again-unmounted").await;
        let restarted = started(&f, &prober);
        assert_eq!(restarted.restore().await.unwrap(), 0);
        restarted
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        restarted
            .download(&film(), "opensubtitles:101", &alice())
            .await
            .unwrap();
        // The volume mounted over the directory the new file went into.
        std::fs::rename(
            f.downloads.dir(),
            f.downloads.dir().with_extension("shadowed"),
        )
        .unwrap();
        std::fs::rename(&mounted, f.downloads.dir()).unwrap();
        let again = started(&f, &prober);
        assert_eq!(again.restore().await.unwrap(), 2);
        assert_eq!(std::fs::read_dir(f.downloads.dir()).unwrap().count(), 2);
    })
    .await
}

/// Review of 0.21.3: the volume mounted while the server runs. A held
/// download whose file is back is a track again before a search shows
/// it as downloaded.
#[tokio::test]
async fn a_held_download_whose_file_is_back_is_a_track_again() {
    crate::catalog::scope::as_person(async move {
        let (f, prober, own, mounted) = two_unmounted("held-back").await;
        let restarted = started(&f, &prober);
        assert_eq!(restarted.restore().await.unwrap(), 0);
        std::fs::remove_dir(f.downloads.dir()).unwrap();
        std::fs::rename(&mounted, f.downloads.dir()).unwrap();
        let found = restarted
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        assert!(
            found
                .results
                .iter()
                .any(|r| r.id == "opensubtitles:101" && r.downloaded)
        );
        assert_eq!(
            prober.describe(&f.media).await.unwrap().subtitles.len(),
            own + 2
        );
    })
    .await
}

/// A download whose request is cancelled as it is kept holds the site's
/// one download at a time to its end: another person asking for the same
/// result meanwhile waits, then gets its track, and the site is asked
/// once.
#[tokio::test]
async fn a_second_asker_waits_for_a_cancelled_download_s_keeping() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("cancel-one-at-a-time", 0).await;
        f.answers_search().await;
        f.serves(101, RUSSIAN.into(), 19).await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let holds = f.downloads.holds.clone();
        cancelled_at(&f, &holds.writing, "opensubtitles:101", &alice()).await;
        let (item, bob) = (film(), bob());
        let bob_asks = f.downloads.download(&item, "opensubtitles:101", &bob);
        let let_go = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            holds.writing.let_go();
        };
        let (got, ()) = tokio::join!(bob_asks, let_go);
        got.unwrap();
        assert_eq!(f.site_calls("/api/v1/download").await, 1);
        assert_eq!(f.store.all_subtitle_downloads().await.unwrap().len(), 1);
    })
    .await
}

/// A download not found by the file's hash, its request cancelled as it
/// is kept, is synced all the same: by its keeping, not its request.
#[tokio::test]
async fn a_download_cancelled_as_it_is_kept_is_synced_all_the_same() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("cancel-sync", 0).await;
        f.answers_search().await;
        f.serves(102, RUSSIAN.into(), 19).await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let holds = f.downloads.holds.clone();
        cancelled_at(&f, &holds.recorded, "opensubtitles:102", &alice()).await;
        // Heard from before the keeping goes on, so no news of it is missed.
        let mut news = f.timings.changes();
        holds.recorded.let_go();
        let again = f
            .downloads
            .download(&film(), "opensubtitles:102", &alice())
            .await
            .unwrap();
        // The sync runs on the keeping's task, after the site's lock that
        // the second request waited on is let go: waited for, not raced.
        let told = synced(&mut news, again.track).await;
        assert_ne!(told.sync, SubtitleSync::Original);
        let descriptor = f.prober.describe(&f.media).await.unwrap();
        let timings = f.timings.timings(&descriptor).await;
        assert_ne!(
            timings[again.track as usize].as_ref().unwrap().sync,
            SubtitleSync::Original
        );
    })
    .await
}

/// A result found by the hash of the file as it was searched is no match
/// for a file put in its place since: it is synced, as one not found by
/// the hash is.
#[tokio::test]
async fn a_hash_match_is_one_for_the_file_searched_only() {
    crate::catalog::scope::as_person(async move {
        let f = fixture("hash-replaced", 0).await;
        f.answers_search().await;
        f.serves(101, RUSSIAN.into(), 19).await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        std::fs::write(&f.media, vec![9u8; 300 * 1024]).unwrap();
        let got = f
            .downloads
            .download(&film(), "opensubtitles:101", &alice())
            .await
            .unwrap();
        let descriptor = f.prober.describe(&f.media).await.unwrap();
        let timings = f.timings.timings(&descriptor).await;
        assert_ne!(
            timings[got.track as usize].as_ref().unwrap().sync,
            SubtitleSync::Original
        );
    })
    .await
}

/// A sign-in that fails asks the site for no download: it is not counted
/// as one whose answer never came, and as many as keep a pair back do
/// not, once the sign-in works again.
#[tokio::test]
async fn a_failed_sign_in_is_no_download_asked() {
    crate::catalog::scope::as_person(async move {
        let f = fixture_with("pair-login-failed", |site| Settings {
            sites: vec![SiteSettings {
                languages: vec!["en".into()],
                kind: SiteKind::OpenSubtitles(opensubtitles::Account {
                    api_url: url::Url::parse(&format!("{}/api/v1", site.uri())).unwrap(),
                    username: Some("alice".into()),
                    password: Some("pw".into()),
                }),
            }],
            daily_limit_per_user: 0,
            daily_limit_per_peer: 0,
        })
        .await;
        f.answers_search().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/login"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(KEPT_FOR_OWN_USERS.into())
            .with_priority(1)
            .mount(&f.site)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/login"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "token": "t" })),
            )
            .mount(&f.site)
            .await;
        f.serves(101, RUSSIAN.into(), 19).await;
        f.downloads
            .search(&film(), None, &alice().actor)
            .await
            .unwrap();
        let pair = pair_of("mzxw6ytbojtg633c");
        for _ in 0..KEPT_FOR_OWN_USERS {
            assert!(matches!(
                f.downloads
                    .download_for_pair(&film(), "opensubtitles:101", &pair)
                    .await,
                Err(DownloadError::Site { .. })
            ));
        }
        assert_eq!(f.site_calls("/api/v1/download").await, 0);
        f.downloads
            .download_for_pair(&film(), "opensubtitles:101", &pair)
            .await
            .expect("no download was asked of the site");
    })
    .await
}
