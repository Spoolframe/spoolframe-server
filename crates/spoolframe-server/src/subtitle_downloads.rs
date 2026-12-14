//! Subtitles from subtitle sites on demand (PX-02): OpenSubtitles, SubDL,
//! or both, as the admin set; searched and downloaded only when someone
//! asks, with the server's one key for each, and kept for everyone on the
//! server.
//!
//! A search asks every site that is on at once and makes one list of what
//! they found; a site that fails or is out of quota leaves the others'
//! results, and the search says how each went. A result is named by its
//! site and the site's id of it: `subdl:3172974-3188291`.
//!
//! A download is checked ([`spoolframe_media::subtitle_file::keep`]: taken
//! out of its zip archive when SubDL sent one, made UTF-8, its format read
//! from its text, its cues read) and kept in
//! `state_dir/subtitles/downloaded`, named by an id of the server's own:
//! nothing a site said is part of a path. It becomes an external text
//! track of its media file at once, after the file's own tracks
//! ([`Prober::set_added_subtitles`]), served as any sidecar. One not found
//! by the file's hash is then synced (PX-03, [`SubtitleTimings::sync`]);
//! one found by it was made for this release. Only OpenSubtitles finds by
//! the hash: every SubDL download is synced.
//!
//! Searches are kept a day per site, item and language: opening the menu
//! twice asks each site once. A download names a result of a search kept
//! for the item, so what is downloaded is what was offered for it. Each
//! user may be held to a daily limit, over every site, and an admin may
//! take downloading from a user; searching is everyone's who can play the
//! item.
//!
//! A paired server's users search and download on this server's items
//! too (P8-07, [`PairAsker`]): all of them together are held to one daily
//! limit (`daily_limit_per_peer`), counted under the pair and recorded as
//! the pair's, by its name, so no user of theirs is named here.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use spoolframe_catalog::{Catalog, CatalogError};
use spoolframe_media::subtitle_file::{self, FileError};
use spoolframe_media::{MediaDescriptor, Prober, SubtitleKind, SubtitleSource, SubtitleStream};
use spoolframe_types::{
    ForcedPreference, Item, MediaId, QuotaOf, SdhPreference, SubtitleDownload, SubtitleDownloaded,
    SubtitleOrigin, SubtitlePreferences, SubtitleResult, SubtitleRole, SubtitleSearch,
    SubtitleSourceState, SubtitleSourceStatus,
};

use crate::principal::Actor;
use crate::store::subtitle_downloads::{DAY_SECS, DownloadRow};
use crate::store::{Store, StoreError};
use crate::subtitle_site::{SiteError, Source};
use crate::subtitle_sync::{SubtitleTimings, TrackRef};
use crate::{opensubtitles, subdl};

/// How long a search is kept per site, item and language.
pub const SEARCH_LIFE: Duration = Duration::from_secs(24 * 60 * 60);

/// The most searches kept; past it the oldest goes.
const MAX_SEARCHES: usize = 1024;

/// The most file hashes kept.
const MAX_HASHES: usize = 4096;

/// `subtitles { … }`, `opensubtitles { … }` and `subdl { … }` as the
/// server uses them. With no site, searching and downloading are off.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    /// The sites on, in the order they are asked; of results that rank
    /// the same, the first site's come first.
    pub sites: Vec<SiteSettings>,
    /// A user's downloads a day, from every site; 0 for no limit.
    pub daily_limit_per_user: u32,
    /// Every user of one paired server's downloads together a day (P8-07);
    /// 0 for no limit.
    pub daily_limit_per_peer: u32,
}

/// One site, as the server uses it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteSettings {
    /// Searched when no language is asked for: `en`, `pt-br`.
    pub languages: Vec<String>,
    pub kind: SiteKind,
}

/// Which site, with the server's key and account for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SiteKind {
    OpenSubtitles(opensubtitles::Account),
    SubDl(subdl::Account),
}

impl SiteSettings {
    pub fn source(&self) -> Source {
        match self.kind {
            SiteKind::OpenSubtitles(_) => Source::OpenSubtitles,
            SiteKind::SubDl(_) => Source::SubDl,
        }
    }
}

/// A site's client, kept while its key and account are the same: a
/// sign-in's token and the pacing of calls go with it.
#[derive(Debug)]
struct Site {
    client: Client,
    /// One download at a time: a result asked for twice at once is
    /// downloaded once, and the site's quota is counted in order. Another
    /// site's downloads do not wait for it. Held by the download's keeping
    /// ([`Finishing`]) to its end, through a request cancelled meanwhile.
    downloading: Arc<tokio::sync::Mutex<()>>,
    /// The account's count, as the site said it at the last download:
    /// none until then, and never from SubDL, which does not say.
    account: Mutex<Option<AccountSaid>>,
    /// When each download was asked of the site whose answer never came
    /// (Z8-05), and by whom (a principal, or a pair's key): the request
    /// was cancelled in flight, or the site failed on it or took too long,
    /// so it may have spent the download, and nothing says so. Kept a day,
    /// or until the site next says what the account has left, which counts
    /// them; counted as spent by pairs' downloads.
    uncertain: Mutex<Vec<(i64, String)>>,
}

/// A site account's downloads, as the site counts them: every app's that
/// uses the account, over the site's own day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountSaid {
    /// Made in its day, when the site says.
    pub used: Option<u32>,
    pub remaining: u32,
    /// When the count starts again, Unix seconds.
    pub resets_at: Option<i64>,
    /// When the site said it, Unix seconds.
    pub at: i64,
}

/// The day's downloads (the last 24 hours, as the daily limit counts
/// them): each site's and each user's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Usage {
    /// The sites on, in the order they are asked.
    pub sites: Vec<SiteUsage>,
    /// 0 for no limit.
    pub daily_limit_per_user: u32,
    /// Each user who downloaded, the most downloads first.
    pub users: Vec<UserUsage>,
    /// 0 for no limit (P8-07).
    pub daily_limit_per_peer: u32,
    /// Each paired server whose users downloaded, as one, the most
    /// downloads first (P8-07).
    pub pairs: Vec<PairUsage>,
}

/// A paired server's users' downloads of the day, together (P8-07).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairUsage {
    /// Its server id.
    pub server_id: String,
    /// Its name when it last downloaded.
    pub name: String,
    pub downloads: u32,
    /// Under the daily limit per pair; `None` without one.
    pub remaining: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteUsage {
    pub source: Source,
    /// This server's downloads from it, everyone's, removed ones too.
    pub downloads: u32,
    pub account: Option<AccountSaid>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserUsage {
    pub principal: String,
    /// The name they last downloaded under; empty when the log has none.
    pub name: String,
    pub downloads: u32,
    /// Under the daily limit; `None` without one.
    pub remaining: Option<u32>,
}

#[derive(Debug)]
enum Client {
    OpenSubtitles(opensubtitles::Site),
    SubDl(subdl::Site),
}

impl Site {
    /// The site said `said` of the account: the downloads asked of it by
    /// then are in its count, those whose answers never came among them.
    fn said(&self, said: AccountSaid) {
        *self.account.lock() = Some(said);
        self.uncertain.lock().retain(|(t, _)| *t > said.at);
    }

    /// How many downloads asked of it in the day to `now` are uncertain:
    /// everyone's, and `key`'s.
    fn uncertain(&self, key: &str, now: i64) -> (usize, usize) {
        let mut uncertain = self.uncertain.lock();
        uncertain.retain(|(t, _)| now - t < DAY_SECS);
        let mine = uncertain.iter().filter(|(_, by)| by == key).count();
        (uncertain.len(), mine)
    }

    /// Blocking: its client reads the system's CA roots.
    fn of(kind: &SiteKind) -> Result<Arc<Site>, reqwest::Error> {
        let client = match kind {
            SiteKind::OpenSubtitles(account) => {
                Client::OpenSubtitles(opensubtitles::Site::new(account.clone())?)
            }
            SiteKind::SubDl(account) => Client::SubDl(subdl::Site::new(account.clone())?),
        };
        Ok(Arc::new(Site {
            client,
            downloading: Arc::default(),
            account: Mutex::new(None),
            uncertain: Mutex::new(Vec::new()),
        }))
    }
}

/// What makes a site's client: [`Site::of`], or a stand-in in tests.
type MakeSite = fn(&SiteKind) -> Result<Arc<Site>, String>;

/// [`Site::of`], its error said.
fn made(kind: &SiteKind) -> Result<Arc<Site>, String> {
    Site::of(kind).map_err(|e| format!("cannot make an HTTPS client: {e}"))
}

/// The sites for `wanted`, in its order: each one of `had` whose account
/// is the same kept, the others made by `make`. Blocking ([`Site::of`]).
fn sites_for(
    had: &[(Arc<Site>, SiteSettings)],
    wanted: Vec<SiteSettings>,
    make: MakeSite,
) -> Result<Vec<(Arc<Site>, SiteSettings)>, String> {
    wanted
        .into_iter()
        .map(|wanted| {
            let kept = had
                .iter()
                .find(|(_, had)| had.kind == wanted.kind)
                .map(|(site, _)| site.clone());
            let site = match kept {
                Some(site) => site,
                None => make(&wanted.kind)?,
            };
            Ok((site, wanted))
        })
        .collect()
}

/// New settings with their sites' clients made ([`SubtitleDownloads::prepare`]),
/// to install.
#[derive(Debug)]
pub struct Prepared {
    sites: Vec<(Arc<Site>, SiteSettings)>,
    per_user: u32,
    per_peer: u32,
}

/// The sites in use, each with the settings it came from.
#[derive(Debug, Clone, Default)]
struct Live {
    sites: Vec<(Arc<Site>, SiteSettings)>,
    daily_limit_per_user: u32,
    daily_limit_per_peer: u32,
}

/// Who asks: their rights, and their name to show on what they download.
#[derive(Debug, Clone)]
pub struct Asker {
    pub actor: Actor,
    pub name: String,
}

/// A paired server's user asking (P8-07): counted, and recorded, as the
/// pair, never as its user.
#[derive(Debug, Clone)]
pub struct PairAsker {
    /// The pair's server id.
    pub server_id: String,
    /// What the pair is called here: shown as who downloaded.
    pub name: String,
    /// The user's subtitle choices on their own server: what results are
    /// ordered by.
    pub subtitles: SubtitlePreferences,
}

/// `subtitles { daily_limit_per_peer }` left out (P8-07): a pair's users
/// download on this server's site account, so they are held to a limit
/// unless the admin says none (0). Not the limit per user's default, which
/// is none.
pub const DEFAULT_DAILY_LIMIT_PER_PEER: u32 = 40;

/// What a pair's downloads are kept under, in place of a principal.
const PAIR_KEY: &str = "pair:";

/// What a pair's download of a result kept already is logged as from: no
/// site's, as no site was asked.
const KEPT_AGAIN: &str = "kept";

/// A pair's searches that reach a site, a day, for each download of its
/// daily limit (G8-03): every one asks a site with this server's key, as a
/// download does. A search answered from the day's kept results is not
/// counted. 0 for no limit, as the limit per pair is.
const SEARCHES_PER_DOWNLOAD: u32 = 10;

/// What a pair never takes a site account's day below (M8-01): half of
/// it, kept for this server's own users, and never fewer than this many
/// downloads; just this many where the site does not say how many were
/// made.
const KEPT_FOR_OWN_USERS: u32 = 5;

/// Whether `account`, as a site last said it at `now`, has no more for a
/// pair than what is kept for this server's own users (M8-01), counting
/// `uncertain` downloads asked of it since whose answers never came as
/// spent (Z8-05). What the site said is taken until its day resets, or for
/// a day without a reset time; before it said anything, nothing is known.
/// [`KEPT_FOR_OWN_USERS`] of them the pair's own (`mine`) keep the pair
/// back either way: a pair's, not every pair's, so one dropping its
/// requests keeps no other back.
fn kept_for_own_users(
    account: Option<AccountSaid>,
    uncertain: usize,
    mine: usize,
    now: i64,
) -> bool {
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    if count(mine) >= KEPT_FOR_OWN_USERS {
        return true;
    }
    let uncertain = count(uncertain);
    let Some(said) = account else {
        return false;
    };
    let current = match said.resets_at {
        Some(resets_at) => now < resets_at,
        None => now < said.at + DAY_SECS,
    };
    let day = said.used.unwrap_or(0).saturating_add(said.remaining);
    current && said.remaining.saturating_sub(uncertain) <= KEPT_FOR_OWN_USERS.max(day / 2)
}

/// A download asked of a site by `by`, uncertain until
/// [`Asking::answered`]: one dropped before it is, its request cancelled
/// in flight or the site failing on it, stays counted in the site's
/// `uncertain` for a day, or until the site says what is left (Z8-05).
struct Asking<'a> {
    site: &'a Site,
    at: i64,
    by: String,
    answered: bool,
}

impl<'a> Asking<'a> {
    fn new(site: &'a Site, by: &str, now: i64) -> Self {
        let mut uncertain = site.uncertain.lock();
        uncertain.retain(|(t, _)| now - t < DAY_SECS);
        uncertain.push((now, by.to_owned()));
        Self {
            site,
            at: now,
            by: by.to_owned(),
            answered: false,
        }
    }

    /// The site answered: what it spent, it says, or it refused.
    fn answered(mut self) {
        self.answered = true;
        let mut uncertain = self.site.uncertain.lock();
        if let Some(at) = uncertain
            .iter()
            .position(|(t, by)| *t == self.at && *by == self.by)
        {
            uncertain.remove(at);
        }
    }
}

/// A download's asks of a site ([`opensubtitles::Site::grant`]): each
/// one an [`Asking`] from when it goes out until the site answers it.
struct Asks<'a> {
    site: &'a Site,
    by: &'a str,
    store: &'a Store,
    asking: Option<Asking<'a>>,
}

impl opensubtitles::Charge for Asks<'_> {
    fn sending(&mut self) {
        self.asking = Some(Asking::new(self.site, self.by, self.store.now()));
    }

    fn answered(&mut self) {
        if let Some(asking) = self.asking.take() {
            asking.answered();
        }
    }
}

impl Drop for Asking<'_> {
    fn drop(&mut self) {
        if !self.answered {
            tracing::info!(
                "a subtitle download got no answer from the site: counted as spent for a day"
            );
        }
    }
}

impl PairAsker {
    /// What its downloads are counted and recorded under.
    pub fn key(&self) -> String {
        format!("{PAIR_KEY}{}", self.server_id)
    }
}

/// Who a download is made by, as it is counted and recorded.
#[derive(Debug, Clone)]
struct By {
    /// A principal, or a pair's key.
    key: String,
    name: String,
    admin: bool,
    /// A pair's: held to the limit per pair.
    pair: bool,
}

impl By {
    fn of(who: &Asker) -> Self {
        Self {
            key: who.actor.principal.to_string(),
            name: who.name.clone(),
            admin: who.actor.admin,
            pair: false,
        }
    }

    fn pair(asker: &PairAsker) -> Self {
        Self {
            key: asker.key(),
            name: asker.name.clone(),
            admin: false,
            pair: true,
        }
    }

    /// A user here, by `principal`, downloading a paired server's item
    /// there (P8-07): held to this server's limit per user.
    fn elsewhere(principal: &str, name: &str) -> Self {
        Self {
            key: principal.to_owned(),
            name: name.to_owned(),
            admin: false,
            pair: false,
        }
    }

    /// The daily limit it is held to: a pair's, or a user's.
    fn limit(&self, live: &Live) -> u32 {
        match self.pair {
            true => live.daily_limit_per_peer,
            false => live.daily_limit_per_user,
        }
    }

    /// Whose quota ran out, as the device is told: `user` for a pair too,
    /// which an app from before P8-07 knows, and which is the user's to
    /// wait out either way.
    fn quota_of(&self) -> QuotaOf {
        QuotaOf::User
    }

    /// Why an admin's refusal refused it.
    fn denied(&self) -> &'static str {
        match self.pair {
            true => "an admin of this server turned subtitle downloads off for the paired server",
            false => "an admin turned subtitle downloads off for you",
        }
    }
}

/// A user's daily limit here held for a download of a paired server's
/// item there (P8-07): from [`SubtitleDownloads::elsewhere`]. Owned, so
/// work of its own may carry it past its request.
pub(crate) struct Elsewhere {
    store: Store,
    _held: crate::keyed_locks::Guard,
    who: By,
    limit: u32,
    used: usize,
}

impl Elsewhere {
    /// The paired server made the download, logged as from `source`:
    /// counted here as one of the user's own. What they have left today;
    /// `None` without a limit. A count that cannot be kept is logged: the
    /// download is the user's all the same.
    pub(crate) async fn downloaded(self, source: &str) -> Option<u32> {
        if let Err(e) = self
            .store
            .log_subtitle_download(&self.who.key, &self.who.name, source)
            .await
        {
            tracing::warn!(error = %e, "a subtitle downloaded on a paired server is not counted here");
            return remaining(self.limit, self.used);
        }
        remaining(self.limit, self.used + 1)
    }
}

/// What is left today under `limit` of `used`; `None` without a limit.
fn remaining(limit: u32, used: usize) -> Option<u32> {
    (limit > 0).then(|| limit.saturating_sub(u32::try_from(used).unwrap_or(u32::MAX)))
}

/// Why a search, download or removal was refused.
#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    #[error("this server has no subtitle source set up")]
    NoSource,
    #[error("{0} not found")]
    NotFound(&'static str),
    /// Not the downloader nor an admin, or a user an admin took
    /// downloading from.
    #[error("{0}")]
    NotAllowed(&'static str),
    /// The user's daily limit (no `site`), or the server's account at
    /// `site`.
    #[error("no subtitle downloads left today")]
    QuotaExhausted {
        whose: QuotaOf,
        resets_at: Option<i64>,
        site: Option<Source>,
    },
    #[error("{0}")]
    InvalidInput(String),
    #[error("{site} {error}")]
    Site { site: Source, error: SiteError },
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    /// The media file cannot be read or described.
    #[error("{0}")]
    Unavailable(String),
    /// The server's own file could not be written or removed.
    #[error("{0}")]
    Io(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl DownloadError {
    /// `error` from `source`: a used-up quota is the server's account's.
    fn of_site(site: Source, error: SiteError) -> Self {
        match error {
            SiteError::QuotaExhausted { resets_at } => DownloadError::QuotaExhausted {
                whose: QuotaOf::Account,
                resets_at,
                site: Some(site),
            },
            error => DownloadError::Site { site, error },
        }
    }
}

/// A media file's hash, and the size and modification time it was made
/// of.
type Hashed = ((u64, u128), Option<String>);

/// One subtitle a site found, as the server offers it.
#[derive(Debug, Clone)]
struct Offer {
    source: Source,
    /// The site's id of it: `5338574`, `3172974-3188291`.
    site_id: String,
    /// What the site downloads it by: OpenSubtitles' file id (its
    /// `site_id`), SubDL's path on its download host.
    fetch: String,
    /// Of a season's pack, the episode's file is taken.
    episode: Option<(u32, u32)>,
    release: String,
    language: String,
    format: Option<String>,
    fps: Option<f64>,
    /// `None` from a site that does not count them (SubDL).
    downloads: Option<u64>,
    /// 0 to 10; `None` from a site that does not rate (SubDL), 0 while
    /// unrated.
    rating: Option<f64>,
    hearing_impaired: bool,
    /// Only the parts in another language (OpenSubtitles'
    /// `foreign_parts_only`).
    forced: bool,
    origin: SubtitleOrigin,
    hash_match: bool,
    /// The file the search hashed, and its stamp then: a hash match is
    /// one for that file only.
    hashed: Option<(PathBuf, (u64, u128))>,
}

impl Offer {
    fn of_opensubtitles(found: &opensubtitles::Found) -> Offer {
        let format = found.file_name.as_deref().and_then(file_format);
        Offer {
            source: Source::OpenSubtitles,
            site_id: found.file_id.to_string(),
            fetch: found.file_id.to_string(),
            episode: None,
            release: found.release.clone(),
            language: found.language.clone(),
            format: format.map(str::to_owned),
            fps: found.fps,
            downloads: Some(found.downloads),
            rating: Some(found.rating),
            hearing_impaired: found.hearing_impaired,
            forced: found.forced,
            origin: if found.ai_translated {
                SubtitleOrigin::Ai
            } else if found.machine_translated {
                SubtitleOrigin::MachineTranslated
            } else {
                SubtitleOrigin::Human
            },
            hash_match: found.hash_match,
            hashed: None,
        }
    }

    fn of_subdl(found: &subdl::Found, episode: Option<(u32, u32)>) -> Offer {
        Offer {
            source: Source::SubDl,
            site_id: found.id.clone(),
            fetch: found.path.clone(),
            episode,
            release: found.release.clone(),
            language: found.language.clone(),
            format: found.format.clone(),
            fps: found.fps,
            downloads: None,
            rating: None,
            // SubDL's own flag says yes to everything (`subdl::Query`).
            hearing_impaired: false,
            // SubDL's answer has no word for foreign parts only.
            forced: false,
            origin: SubtitleOrigin::Human,
            hash_match: false,
            hashed: None,
        }
    }

    /// What a result names it by.
    fn result_id(&self) -> String {
        format!("{}:{}", self.source.id(), self.site_id)
    }
}

/// A search a site answered, kept.
#[derive(Debug, Clone)]
struct Kept {
    at: Instant,
    found: Arc<Vec<Offer>>,
}

/// A search's key: the site, the item, the languages.
type SearchKey = (Source, String, Vec<String>);

/// What the sites are asked about an item, read from the catalog once
/// per search, when a site is asked.
#[derive(Debug)]
struct Subject {
    item: Item,
    media: PathBuf,
    imdb: Option<u64>,
    tmdb: Option<u64>,
    /// An episode's show's IMDb and TMDB ids, read when a site needs them:
    /// SubDL always (it lists a show's subtitles), OpenSubtitles when the
    /// episode has none of its own.
    show: tokio::sync::OnceCell<(Option<u64>, Option<u64>)>,
}

/// An episode's show's ids, from the catalog; none for a film, and none
/// when the catalog cannot say.
async fn show_ids(subject: &Subject, catalog: &dyn Catalog) -> (Option<u64>, Option<u64>) {
    let Item::Episode(episode) = &subject.item else {
        return (None, None);
    };
    *subject
        .show
        .get_or_init(|| async {
            site_ids(
                &catalog
                    .external_ids(&episode.show_id)
                    .await
                    .unwrap_or_default(),
            )
        })
        .await
}

pub struct SubtitleDownloads {
    store: Store,
    catalog: Arc<dyn Catalog>,
    prober: Arc<Prober>,
    timings: Arc<SubtitleTimings>,
    /// `state_dir/subtitles/downloaded`.
    dir: PathBuf,
    live: Mutex<Live>,
    searches: Mutex<HashMap<SearchKey, Kept>>,
    /// Each media file's hash, by its path, size and modification time.
    hashes: Mutex<HashMap<PathBuf, Hashed>>,
    /// Each downloader's (a principal's, or a pair's key) daily limit,
    /// held from its check until its download is counted: two downloads
    /// at once never both take the last one. A download's keeping carries
    /// the hold ([`finish`]).
    limits: crate::keyed_locks::KeyedLocks,
    /// Each media file's downloads, by its path, held from a write of
    /// them (a download kept, or removed) until the file is given what
    /// that write read: two writes at once, one from each site, give it
    /// in the order they were made, so the last one's list is what it
    /// has.
    files: crate::keyed_locks::KeyedLocks,
    /// Downloads a start held, their file gone ([`Self::hold_lost`]): not
    /// given as tracks until their file is seen again
    /// ([`Self::give_back`]).
    held: Mutex<HashSet<String>>,
    /// The downloads a site spent that are not kept as rows yet, by
    /// downloader: counted against its day as the rows are.
    spent: Arc<Spent>,
    /// Each pair's searches that reached a site in the last day, by its
    /// key, as Unix seconds (G8-03). Held here, not in the store: a
    /// restart forgets them, as it forgets the kept searches.
    pair_searches: Mutex<HashMap<String, Vec<i64>>>,
    /// Where a test holds a download's keeping.
    #[cfg(any(test, feature = "test-support"))]
    pub holds: Arc<KeepHolds>,
}

/// The holds on a download's keeping: before its file is written, once the
/// file is in place and before its row is, once the row is written, and
/// before a download not matched by hash is synced.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Default)]
pub struct KeepHolds {
    pub writing: crate::test_holds::Held,
    pub recording: crate::test_holds::Held,
    pub recorded: crate::test_holds::Held,
    pub syncing: crate::test_holds::Held,
}

/// Each downloader's downloads a site spent that are not kept as rows yet,
/// by its key (a principal, or a pair's), with when and the row id each
/// would be kept as: the site counts a download as it grants it, so one
/// whose request is cancelled as its file is fetched, or whose keeping
/// fails, still takes one of the downloader's day. Until its row is
/// written, which counts it from then on, or for a day. Held here, not in
/// the store: a restart forgets them, as it forgets the pairs' searches.
#[derive(Debug, Default)]
struct Spent(Mutex<HashMap<String, Vec<(i64, String)>>>);

impl Spent {
    /// `key`'s download, to be kept as row `id`, spent at the site at `at`.
    fn add(&self, key: &str, id: &str, at: i64) {
        let mut spent = self.0.lock();
        spent.retain(|_, of| {
            of.retain(|(t, _)| at - t < DAY_SECS);
            !of.is_empty()
        });
        spent
            .entry(key.to_owned())
            .or_default()
            .push((at, id.to_owned()));
    }

    /// `key`'s download `id` is kept: its row counts it.
    fn kept(&self, key: &str, id: &str) {
        let mut spent = self.0.lock();
        if let Some(of) = spent.get_mut(key) {
            of.retain(|(_, kept)| kept != id);
            if of.is_empty() {
                spent.remove(key);
            }
        }
    }

    /// When each of `key`'s spent in the day to `now` was.
    fn of(&self, key: &str, now: i64) -> Vec<i64> {
        self.0
            .lock()
            .get(key)
            .map_or_else(Vec::new, |of| in_the_day(of, now).collect())
    }

    /// How many each downloader spent in the day to `now`, as [`Spent::of`]
    /// counts them: what the admin's usage adds to the rows.
    fn counts(&self, now: i64) -> Vec<(String, usize)> {
        self.0
            .lock()
            .iter()
            .map(|(key, of)| (key.clone(), in_the_day(of, now).count()))
            .filter(|(_, n)| *n > 0)
            .collect()
    }
}

/// When each of `of` spent in the day to `now` was.
fn in_the_day(of: &[(i64, String)], now: i64) -> impl Iterator<Item = i64> + '_ {
    of.iter()
        .map(|(t, _)| *t)
        .filter(move |t| now - t < DAY_SECS)
}

/// How long keeping a downloaded file and its row may take: a local write
/// and a store transaction. Past it the download fails, and its file goes
/// unless it is not known whether its row landed.
const FINISH_WAIT: Duration = Duration::from_secs(30);

/// A download fetched and read, to keep: its file, its row, and the
/// downloader's daily limit, held until the row is counted or the file
/// gone.
struct Finishing {
    store: Store,
    prober: Arc<Prober>,
    dir: PathBuf,
    media: PathBuf,
    row: DownloadRow,
    /// The row this one replaces: the same result, its file lost.
    replacing: Option<String>,
    bytes: Vec<u8>,
    limit: crate::keyed_locks::Guard,
    /// The site's one download at a time ([`Site::downloading`]): a
    /// second asking for the same result waits, then finds this one's row.
    one: tokio::sync::OwnedMutexGuard<()>,
    /// The media file's downloads' hold ([`SubtitleDownloads::files`]),
    /// until it is given them.
    file_hold: crate::keyed_locks::Guard,
    /// Where the download is counted until its row is.
    spent: Arc<Spent>,
    /// Synced once kept, by the item's id, when it was not found by the
    /// file's hash (PX-03): by the keeping, so a request cancelled
    /// meanwhile still has it synced.
    sync: Option<(MediaId, Arc<SubtitleTimings>)>,
    #[cfg(any(test, feature = "test-support"))]
    holds: Arc<KeepHolds>,
}

/// Keep `finishing` as its file and its row within [`FINISH_WAIT`], then
/// give its media file its downloads as the row's transaction read them:
/// on a task of its own, so a request cancelled meanwhile ends with a
/// recorded, counted file or no file at all, the downloader's limit held
/// until then. Nothing is read once the download is counted, so nothing
/// fails it then.
async fn finish(finishing: Finishing) -> Result<(), DownloadError> {
    let Finishing {
        store,
        prober,
        dir,
        media,
        row,
        replacing,
        bytes,
        limit,
        one,
        file_hold,
        spent,
        sync,
        #[cfg(any(test, feature = "test-support"))]
        holds,
    } = finishing;
    // Held until the row is kept and the media file given it; not
    // through the sync, which a slow mount can hold up for every
    // download from the site.
    let held = (limit, one, file_hold);
    let file = file_of(&dir, &row);
    // The media file's downloads with this one, as the transaction that
    // kept it read them.
    let mut of_file = Vec::new();
    let kept = tokio::time::timeout(FINISH_WAIT, async {
        #[cfg(any(test, feature = "test-support"))]
        holds.writing.wait().await;
        write_into_place(&file, &bytes).await?;
        #[cfg(any(test, feature = "test-support"))]
        holds.recording.wait().await;
        of_file = store
            .replace_subtitle_download(&row, replacing.as_deref())
            .await?;
        #[cfg(any(test, feature = "test-support"))]
        holds.recorded.wait().await;
        Ok::<(), DownloadError>(())
    })
    .await;
    // Whether the file goes with the failure: not when it is not known
    // whether its row landed.
    let (failed, file_goes) = match kept {
        Ok(Ok(())) => (None, true),
        Ok(Err(e)) => (Some(e), true),
        // The wait up with the commit in flight: the row decides, read
        // with the file's other downloads, which the file is given.
        Err(_) => match store
            .subtitle_downloads_of_file(&media.display().to_string())
            .await
        {
            Ok(rows) if rows.iter().any(|r| r.id == row.id) => {
                of_file = rows;
                (None, true)
            }
            Ok(_) => (
                Some(DownloadError::Io(
                    "the subtitle was not kept in time".into(),
                )),
                true,
            ),
            // The row may have landed and the file be the record's: it
            // stays, and the next start gives the media file it or
            // removes it ([`SubtitleDownloads::restore`]).
            Err(e) => {
                tracing::warn!(
                    file = %file.display(),
                    error = %e,
                    "cannot tell whether a subtitle download was kept; its file stays"
                );
                (
                    Some(DownloadError::Io(
                        "the subtitle may not have been kept in time".into(),
                    )),
                    false,
                )
            }
        },
    };
    if let Some(e) = failed {
        let _ = tokio::fs::remove_file(file.with_extension("partial")).await;
        if file_goes {
            let _ = tokio::fs::remove_file(&file).await;
        }
        return Err(e);
    }
    // Counted by its row from now on, the limit still held.
    spent.kept(&row.downloaded_by, &row.id);
    give(&prober, &dir, &media, of_file).await;
    drop(held);
    if let Some((id, timings)) = sync {
        #[cfg(any(test, feature = "test-support"))]
        holds.syncing.wait().await;
        sync_download(&prober, &timings, &id, &media, &file).await;
    }
    Ok(())
}

/// Whether `media` is still the file `offer` was found by the hash of:
/// a hash match, of the same path, stamped as it was when hashed.
async fn still_hashed(offer: &Offer, media: &Path) -> bool {
    match &offer.hashed {
        Some((path, hashed)) if offer.hash_match && path == media => crate::files::stamp(media)
            .await
            .is_ok_and(|now| now == *hashed),
        _ => false,
    }
}

/// The descriptor of `media`; one that cannot be read is logged, and
/// unavailable to the client.
async fn describe(prober: &Prober, media: &Path) -> Result<Arc<MediaDescriptor>, DownloadError> {
    prober.describe(media).await.map_err(|e| {
        tracing::warn!(media = %media.display(), error = %e, "cannot describe a media file");
        DownloadError::Unavailable("the media file could not be read".into())
    })
}

/// Sync the download at `file`, in the background (PX-03): it was not
/// made for this release. It is served as it came meanwhile.
async fn sync_download(
    prober: &Prober,
    timings: &Arc<SubtitleTimings>,
    id: &MediaId,
    media: &Path,
    file: &Path,
) {
    let synced = async {
        let descriptor = describe(prober, media).await?;
        let index = track_index(&descriptor, file)
            .ok_or(DownloadError::NotFound("the downloaded track"))?;
        timings
            .sync(TrackRef {
                id: id.clone(),
                media: media.to_owned(),
                descriptor,
                index,
            })
            .await
            .map_err(|e| DownloadError::Io(e.to_string()))
    }
    .await;
    if let Err(e) = synced {
        tracing::warn!(%id, error = %e, "cannot sync a downloaded subtitle");
    }
}

/// Give the media file at `media` `rows`, its downloads as the write that
/// left them read them, under the file's hold: the last write's are what
/// it has. A held row, its file gone, is left out, as a start leaves it
/// out ([`SubtitleDownloads::restore`]): a track that cannot be opened.
async fn give(prober: &Prober, dir: &Path, media: &Path, rows: Vec<DownloadRow>) {
    let (present, _held) = with_files(dir, rows).await;
    let streams = present.iter().map(|r| stream(dir, r)).collect();
    prober.set_added_subtitles(media, streams);
}

/// `rows` split into those whose file is there, or cannot be told about,
/// and those whose file is plainly gone.
async fn with_files(dir: &Path, rows: Vec<DownloadRow>) -> (Vec<DownloadRow>, Vec<DownloadRow>) {
    let mut present = Vec::with_capacity(rows.len());
    let mut gone = Vec::new();
    for row in rows {
        if matches!(tokio::fs::try_exists(file_of(dir, &row)).await, Ok(false)) {
            gone.push(row);
        } else {
            present.push(row);
        }
    }
    (present, gone)
}

fn file_of(dir: &Path, row: &DownloadRow) -> PathBuf {
    // The extension is one of three the server wrote; the id its own.
    dir.join(format!("{}.{}", row.id, row.format))
}

/// Whether `path` is named as the server names a download's file
/// ([`file_of`]) or one being written ([`write_into_place`]): a download
/// id, 32 hex digits, and a subtitle's extension or `partial`.
fn is_download_file(path: &Path) -> bool {
    let (Some(stem), Some(extension)) = (
        path.file_stem().and_then(|s| s.to_str()),
        path.extension().and_then(|e| e.to_str()),
    ) else {
        return false;
    };
    download_id(stem) && matches!(extension, "srt" | "ass" | "vtt" | "partial")
}

/// Whether `stem` is an id the server gives a download: a UUIDv4 as 32
/// lowercase hex digits (`Uuid::new_v4().simple()`), its version digit
/// `4` and its variant digit `8` to `b`. A name of 32 hex digits
/// otherwise (a checksum an operator named a file by) is not one.
fn download_id(stem: &str) -> bool {
    let bytes = stem.as_bytes();
    bytes.len() == 32
        && bytes.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && bytes[12] == b'4'
        && matches!(bytes[16], b'8' | b'9' | b'a' | b'b')
}

/// `row`'s track, as the media file lists it: titled by its site.
fn stream(dir: &Path, row: &DownloadRow) -> SubtitleStream {
    let codec = match row.format.as_str() {
        "ass" => "ass",
        "vtt" => "webvtt",
        _ => "subrip",
    };
    let role = if row.forced {
        SubtitleRole::Forced
    } else if row.hearing_impaired {
        SubtitleRole::Sdh
    } else {
        SubtitleRole::Full
    };
    SubtitleStream {
        source: SubtitleSource::External {
            path: file_of(dir, row),
        },
        codec: codec.into(),
        kind: SubtitleKind::Text,
        language: Some(primary_language(&row.language)),
        title: Some(Source::name_of(&row.source).into()),
        forced: row.forced,
        default: false,
        role,
    }
}

/// What [`SubtitleDownloads::hold_lost`] found.
struct Restored {
    /// Rows whose file is there, or cannot be told about.
    present: Vec<DownloadRow>,
    /// Rows whose file is gone, kept: their volume may not be mounted.
    held: Vec<DownloadRow>,
}

impl std::fmt::Debug for SubtitleDownloads {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubtitleDownloads")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl SubtitleDownloads {
    /// Downloads kept in `dir`, set up as `settings` say. Blocking (it
    /// makes `dir`, and reads the system's CA roots): its callers run it
    /// off the async workers.
    pub fn new(
        store: Store,
        catalog: Arc<dyn Catalog>,
        prober: Arc<Prober>,
        timings: Arc<SubtitleTimings>,
        dir: PathBuf,
        settings: Settings,
    ) -> std::io::Result<Self> {
        Self::new_making(store, catalog, prober, timings, dir, settings, made)
    }

    /// [`SubtitleDownloads::new`], each site's client made by `make`. A
    /// client that cannot be made (no CA roots) starts it with no site,
    /// and says so, as a live change to such settings is refused.
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
    )]
    fn new_making(
        store: Store,
        catalog: Arc<dyn Catalog>,
        prober: Arc<Prober>,
        timings: Arc<SubtitleTimings>,
        dir: PathBuf,
        settings: Settings,
        make: MakeSite,
    ) -> std::io::Result<Self> {
        crate::files::private_dir(&dir)?;
        let this = Self {
            store,
            catalog,
            prober,
            timings,
            dir,
            live: Mutex::new(Live::default()),
            searches: Mutex::new(HashMap::new()),
            hashes: Mutex::new(HashMap::new()),
            limits: Default::default(),
            files: Default::default(),
            spent: Arc::default(),
            pair_searches: Mutex::new(HashMap::new()),
            held: Mutex::default(),
            #[cfg(any(test, feature = "test-support"))]
            holds: Arc::default(),
        };
        let sites = sites_for(&[], settings.sites, make).unwrap_or_else(|e| {
            tracing::error!(
                error = %e,
                "subtitle downloads are off: no subtitle site can be asked"
            );
            Vec::new()
        });
        this.install(Prepared {
            sites,
            per_user: settings.daily_limit_per_user,
            per_peer: settings.daily_limit_per_peer,
        });
        Ok(this)
    }

    /// Where the downloads are.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// `settings` ready to use ([`SubtitleDownloads::install`]): a site
    /// whose account is the same keeps its client; a new site's client
    /// is made on the blocking pool (it reads the system's CA roots).
    /// Refused when one cannot be made (no CA roots): the settings are
    /// then not to be saved.
    pub async fn prepare(&self, settings: Settings) -> Result<Prepared, String> {
        let had = self.live.lock().sites.clone();
        let Settings {
            sites,
            daily_limit_per_user,
            daily_limit_per_peer,
        } = settings;
        let sites = tokio::task::spawn_blocking(move || sites_for(&had, sites, made))
            .await
            .map_err(|e| format!("cannot make the subtitle sites' clients: {e}"))??;
        Ok(Prepared {
            sites,
            per_user: daily_limit_per_user,
            per_peer: daily_limit_per_peer,
        })
    }

    /// Use `settings` from now on (a live setting): no site turns
    /// searching and downloading off. What was downloaded stays. A site
    /// whose account is the same keeps its client; a changed one signs in
    /// again. The searches kept stay. Settings whose client cannot be made
    /// ([`SubtitleDownloads::prepare`]) leave those in use as they were,
    /// and say so.
    pub async fn configure(&self, settings: Settings) {
        match self.prepare(settings).await {
            Ok(prepared) => self.install(prepared),
            Err(e) => tracing::error!(
                error = %e,
                "the subtitle sites' new settings are not used"
            ),
        }
    }

    /// Use `prepared`'s sites and limits from now on.
    pub fn install(&self, prepared: Prepared) {
        *self.live.lock() = Live {
            sites: prepared.sites,
            daily_limit_per_user: prepared.per_user,
            daily_limit_per_peer: prepared.per_peer,
        };
    }

    /// Whether any site is set up.
    pub fn is_on(&self) -> bool {
        !self.live.lock().sites.is_empty()
    }

    /// The sites set up, in the order they are asked.
    pub fn sources(&self) -> Vec<Source> {
        self.live
            .lock()
            .sites
            .iter()
            .map(|(_, s)| s.source())
            .collect()
    }

    fn live(&self) -> Result<Live, DownloadError> {
        let live = self.live.lock().clone();
        if live.sites.is_empty() {
            return Err(DownloadError::NoSource);
        }
        Ok(live)
    }

    /// Give each media file its downloads, as the server starts; files the
    /// server wrote in the directory that no download names (a download
    /// cut short by a stop) are removed. Anything else there is left: the
    /// directory may be one the operator put elsewhere, among their own
    /// files.
    pub async fn restore(&self) -> Result<usize, DownloadError> {
        let Restored { present, held } = self
            .hold_lost(self.store.all_subtitle_downloads().await?)
            .await;
        *self.held.lock() = held.iter().map(|r| r.id.clone()).collect();
        let mut by_file: HashMap<&str, Vec<&DownloadRow>> = HashMap::new();
        for row in &present {
            by_file.entry(&row.media_path).or_default().push(row);
        }
        for (media, rows) in &by_file {
            let streams = rows.iter().map(|r| stream(&self.dir, r)).collect();
            self.prober.set_added_subtitles(Path::new(media), streams);
        }
        // A held row's file is still the record's: kept for when its
        // volume is back.
        let named: HashSet<PathBuf> = present
            .iter()
            .chain(&held)
            .map(|r| file_of(&self.dir, r))
            .collect();
        let mut entries = tokio::fs::read_dir(&self.dir)
            .await
            .map_err(|e| DownloadError::Io(e.to_string()))?;
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            // Not followed: a link is never the server's.
            let is_file = entry.file_type().await.is_ok_and(|t| t.is_file());
            if is_file && is_download_file(&path) && !named.contains(&path) {
                tracing::info!(file = %path.display(), "removing a subtitle download no record names");
                let _ = tokio::fs::remove_file(&path).await;
            }
        }
        Ok(present.len())
    }

    /// `rows` split by whether their file is there. None is forgotten: a
    /// file missing at a start may be on a volume not mounted yet, its
    /// mount point an empty directory `new` made `downloaded` in, and a
    /// row forgotten then would have its file swept as no record's once
    /// the volume is back. A held row is not given as a track (its file
    /// cannot be opened), is not offered as downloaded, and is replaced
    /// when its result is downloaded again (`download_by`); an admin may
    /// remove it. One whose file cannot be told about is present.
    async fn hold_lost(&self, rows: Vec<DownloadRow>) -> Restored {
        let (present, held) = with_files(&self.dir, rows).await;
        if !held.is_empty() {
            tracing::warn!(
                dir = %self.dir.display(),
                held = held.len(),
                present = present.len(),
                "some downloaded subtitles' files are not in the directory: their records are \
                 kept, as its volume may not be mounted. Each is downloaded again when asked for; \
                 an admin can remove them"
            );
        }
        Restored { present, held }
    }

    /// Search every site that is on for item `id`'s subtitles in
    /// `language`, or in each site's languages, at once, for `who`: the
    /// results ordered, and some left out, by their SDH and forced
    /// preferences (`order`). When every site failed, the first one's
    /// error.
    pub async fn search(
        &self,
        id: &MediaId,
        language: Option<&str>,
        who: &Actor,
    ) -> Result<SubtitleSearch, DownloadError> {
        let live = self.live()?;
        let wanted = self.store.track_preferences(who.principal).await?.subtitles;
        self.search_with(live, id, language, &wanted, None).await
    }

    /// [`SubtitleDownloads::search`] for a paired server's user (P8-07),
    /// ordered by their own choices.
    pub async fn search_for_pair(
        &self,
        id: &MediaId,
        language: Option<&str>,
        who: &PairAsker,
    ) -> Result<SubtitleSearch, DownloadError> {
        let live = self.live()?;
        let budget = live
            .daily_limit_per_peer
            .saturating_mul(SEARCHES_PER_DOWNLOAD);
        let key = who.key();
        self.search_with(live, id, language, &who.subtitles, Some((&key, budget)))
            .await
    }

    /// [`SubtitleDownloads::search`] with the sites `live`, ordered by
    /// `wanted`; a pair's, by its key, held to its day's searches.
    async fn search_with(
        &self,
        live: Live,
        id: &MediaId,
        language: Option<&str>,
        wanted: &SubtitlePreferences,
        pair: Option<(&str, u32)>,
    ) -> Result<SubtitleSearch, DownloadError> {
        let asked = language.map(language_code).transpose()?;
        self.check_visible(id).await?;
        if let Some((key, budget)) = pair {
            let asks_a_site = live.sites.iter().any(|(_, settings)| {
                let languages = match &asked {
                    Some(language) => vec![language.clone()],
                    None => settings.languages.clone(),
                };
                self.kept(&(settings.source(), id.to_string(), languages))
                    .is_none()
            });
            if asks_a_site {
                self.count_pair_search(key, budget)?;
            }
        }
        // The item is read, and the file hashed, only when a site is asked
        // (not all it found is kept from the last day).
        let subject = tokio::sync::OnceCell::new();
        let searches = live.sites.iter().map(|(site, settings)| {
            let languages = match &asked {
                Some(language) => vec![language.clone()],
                None => settings.languages.clone(),
            };
            let key = (settings.source(), id.to_string(), languages);
            let subject = &subject;
            async move {
                let found = match self.kept(&key) {
                    Some(found) => Ok(found),
                    None => {
                        let subject = subject.get_or_try_init(|| self.subject(id)).await?;
                        self.site_search(site, subject, key).await
                    }
                };
                Ok::<_, DownloadError>((settings.source(), found))
            }
        });
        let answers = futures_util::future::join_all(searches)
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()?;
        let mut sources = Vec::new();
        let mut offers = Vec::new();
        let mut first_failure = None;
        for (source, answer) in answers {
            let state = match answer {
                Ok(found) => {
                    let state = SubtitleSourceState::Found {
                        found: u32::try_from(found.len()).unwrap_or(u32::MAX),
                    };
                    offers.extend(found.iter().cloned());
                    state
                }
                Err(error) => {
                    // Its own words stay in the log: they may name the
                    // key's account, or be anything a site sends.
                    tracing::info!(%id, %source, %error, "a subtitle site's search failed");
                    let state = match &error {
                        SiteError::QuotaExhausted { resets_at } => {
                            SubtitleSourceState::QuotaExhausted {
                                resets_at: *resets_at,
                            }
                        }
                        SiteError::RateLimited { retry_after_ms } => {
                            SubtitleSourceState::RateLimited {
                                retry_after_ms: *retry_after_ms,
                            }
                        }
                        other => SubtitleSourceState::Failed {
                            message: other.user_message(source),
                        },
                    };
                    first_failure.get_or_insert(DownloadError::of_site(source, error));
                    state
                }
            };
            sources.push(SubtitleSourceStatus {
                source: source.id().into(),
                state,
            });
        }
        if let Some(failure) = first_failure
            && sources
                .iter()
                .all(|s| !matches!(s.state, SubtitleSourceState::Found { .. }))
        {
            return Err(failure);
        }
        // A hash match is of the file as it was hashed: a search kept
        // from before it was replaced does not offer one for the new file.
        let mut stamps: HashMap<PathBuf, Option<(u64, u128)>> = HashMap::new();
        for offer in &mut offers {
            let Some((path, stamp)) = offer.hashed.as_ref().filter(|_| offer.hash_match) else {
                continue;
            };
            if !stamps.contains_key(path) {
                let now = crate::files::stamp(path).await.ok();
                stamps.insert(path.clone(), now);
            }
            if stamps[path] != Some(*stamp) {
                offer.hash_match = false;
            }
        }
        let rejected: HashSet<(String, String)> = self
            .store
            .subtitle_rejections(&id.to_string())
            .await?
            .into_iter()
            .collect();
        // A held row, its file gone, is not downloaded: offered again, so
        // downloading it replaces the row (`download_by`).
        let (kept, _held) = with_files(
            &self.dir,
            self.store.subtitle_downloads(&id.to_string()).await?,
        )
        .await;
        // Shown as downloaded only once it is a track again.
        self.give_back(&kept).await?;
        let downloaded: HashSet<(String, String)> =
            kept.into_iter().map(|r| (r.source, r.file_id)).collect();
        let mut results: Vec<SubtitleResult> = offers
            .iter()
            .map(|offer| {
                let key = (offer.source.id().to_owned(), offer.site_id.clone());
                result(offer, rejected.contains(&key), downloaded.contains(&key))
            })
            .collect();
        order(&mut results, wanted);
        let languages = match asked {
            Some(language) => vec![language],
            None => dedupe(
                live.sites
                    .iter()
                    .flat_map(|(_, settings)| settings.languages.iter().cloned()),
            ),
        };
        Ok(SubtitleSearch {
            languages,
            results,
            sources,
        })
    }

    /// Count a search of pair `key`'s that asks a site, under its day's
    /// `budget` (0 for none): refused past it, as its downloads are past
    /// their limit (G8-03). Every pair's searches older than a day go.
    fn count_pair_search(&self, key: &str, budget: u32) -> Result<(), DownloadError> {
        let now = self.store.now();
        let mut searches = self.pair_searches.lock();
        searches.retain(|_, at| {
            at.retain(|t| now - t < DAY_SECS);
            !at.is_empty()
        });
        let at = searches.entry(key.to_owned()).or_default();
        if budget > 0 && at.len() >= budget as usize {
            return Err(DownloadError::QuotaExhausted {
                whose: QuotaOf::User,
                resets_at: at.first().map(|t| t + DAY_SECS),
                site: None,
            });
        }
        at.push(now);
        Ok(())
    }

    /// One site's results for the item, kept a day under `key`.
    async fn site_search(
        &self,
        site: &Site,
        subject: &Subject,
        key: SearchKey,
    ) -> Result<Arc<Vec<Offer>>, SiteError> {
        let languages = &key.2;
        let found: Vec<Offer> = match &site.client {
            Client::OpenSubtitles(site) => {
                // Stamped before it is hashed: a file changed meanwhile is
                // then not the one stamped, and no match.
                let stamp = crate::files::stamp(&subject.media).await.ok();
                let hash = self.hash(&subject.media).await;
                let hashed = stamp
                    .filter(|_| hash.is_some())
                    .map(|stamp| (subject.media.clone(), stamp));
                let (show_imdb, show_tmdb) = if subject.imdb.is_none() && subject.tmdb.is_none() {
                    show_ids(subject, self.catalog.as_ref()).await
                } else {
                    (None, None)
                };
                let query = opensubtitles_query(subject, hash, show_imdb, show_tmdb, languages);
                site.search(&query)
                    .await?
                    .iter()
                    .map(|found| Offer {
                        hashed: hashed.clone(),
                        ..Offer::of_opensubtitles(found)
                    })
                    .collect()
            }
            Client::SubDl(site) => {
                let episode = match &subject.item {
                    Item::Episode(e) => Some((e.season, e.episode)),
                    _ => None,
                };
                let (show_imdb, show_tmdb) = show_ids(subject, self.catalog.as_ref()).await;
                site.search(&subdl_query(subject, show_imdb, show_tmdb, languages))
                    .await?
                    .iter()
                    .map(|f| Offer::of_subdl(f, episode))
                    .collect()
            }
        };
        let found = Arc::new(found);
        self.keep(key, found.clone());
        Ok(found)
    }

    fn kept(&self, key: &SearchKey) -> Option<Arc<Vec<Offer>>> {
        let now = self.store.clock().now();
        self.searches
            .lock()
            .get(key)
            .filter(|k| now.duration_since(k.at) < SEARCH_LIFE)
            .map(|k| k.found.clone())
    }

    fn keep(&self, key: SearchKey, found: Arc<Vec<Offer>>) {
        let now = self.store.clock().now();
        let mut searches = self.searches.lock();
        searches.retain(|_, k| now.duration_since(k.at) < SEARCH_LIFE);
        if searches.len() >= MAX_SEARCHES
            && let Some(oldest) = searches
                .iter()
                .min_by_key(|(_, k)| k.at)
                .map(|(key, _)| key.clone())
        {
            searches.remove(&oldest);
        }
        searches.insert(key, Kept { at: now, found });
    }

    /// Result `site_id` of `source` of a search kept for item `id`.
    fn offered(&self, id: &MediaId, source: Source, site_id: &str) -> Option<Offer> {
        let now = self.store.clock().now();
        let id = id.to_string();
        self.searches
            .lock()
            .iter()
            .filter(|((s, item, _), k)| {
                *s == source && *item == id && now.duration_since(k.at) < SEARCH_LIFE
            })
            .find_map(|(_, k)| k.found.iter().find(|f| f.site_id == site_id).cloned())
    }

    /// Whether item `id` is served to the request this runs in: refused,
    /// as the item itself is, to a person whose library holding it is
    /// hidden from them (P9-12). A search kept, a download kept and a
    /// removal read nothing of the item otherwise. The catalog keeps the
    /// item's reply, so a search that asks a site reads it once.
    async fn check_visible(&self, id: &MediaId) -> Result<(), DownloadError> {
        self.catalog.item(id).await?;
        Ok(())
    }

    /// Give a media file its tracks again when a held download of `rows`,
    /// their files there, has its file back (a volume mounted while the
    /// server runs): its row was left out of the tracks at the start.
    async fn give_back(&self, rows: &[DownloadRow]) -> Result<(), DownloadError> {
        let back: Vec<&DownloadRow> = {
            let held = self.held.lock();
            rows.iter().filter(|r| held.contains(&r.id)).collect()
        };
        let media: HashSet<&str> = back.iter().map(|r| r.media_path.as_str()).collect();
        for media in media {
            let _hold = self.files.lock(media).await;
            let of_file = self.store.subtitle_downloads_of_file(media).await?;
            give(&self.prober, &self.dir, Path::new(media), of_file).await;
        }
        let mut held = self.held.lock();
        for row in back {
            held.remove(&row.id);
        }
        Ok(())
    }

    /// Whether a download of item `id` may be removed in the request this
    /// runs in, as far as the item's sources go. Only a person with
    /// sources hidden from them is asked about (P9-12): an admin's
    /// removal, or one of a person who sees everything, needs nothing of
    /// the catalog, so an item gone from it, or Plex not answering, never
    /// keeps a download that is not wanted. An item the whole catalog no
    /// longer has is hidden from nobody: its downloader or an admin may
    /// remove what was downloaded for it. One the whole catalog has but
    /// they are not served is refused, as is any error that leaves that
    /// unknown.
    async fn check_removable(&self, id: &MediaId) -> Result<(), DownloadError> {
        if crate::catalog::scope::seen_now() == crate::catalog::scope::Seen::Everything {
            return Ok(());
        }
        match self.catalog.item(id).await {
            Ok(_) => Ok(()),
            Err(CatalogError::NotFound(_)) => {
                match crate::catalog::scope::whole(
                    "whether the item left the catalog, or is only hidden from them",
                    self.catalog.item(id),
                )
                .await
                {
                    Err(CatalogError::NotFound(_)) => Ok(()),
                    // Theirs to see no longer: as not found to them.
                    Ok(_) => Err(CatalogError::NotFound(id.to_string()).into()),
                    Err(e) => Err(e.into()),
                }
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Item `id` as the sites are asked about it: its ids and its media
    /// file; an episode's show's ids are read later, by a site that needs
    /// them.
    async fn subject(&self, id: &MediaId) -> Result<Subject, DownloadError> {
        let (found, media) = tokio::join!(self.catalog.item(id), self.catalog.media_path(id));
        let found = found?;
        if !matches!(found.item, Item::Movie(_) | Item::Episode(_)) {
            return Err(DownloadError::InvalidInput(
                "only a film or an episode has subtitles to find".into(),
            ));
        }
        let (imdb, tmdb) = site_ids(&found.external_ids);
        Ok(Subject {
            item: found.item,
            media: media?,
            imdb,
            tmdb,
            show: tokio::sync::OnceCell::new(),
        })
    }

    /// The OpenSubtitles hash of `media`, made once while the file is as it
    /// is; `None` when it cannot be read (the search goes on by id).
    async fn hash(&self, media: &Path) -> Option<String> {
        let stamp = crate::files::stamp(media).await.ok()?;
        if let Some((kept, hash)) = self.hashes.lock().get(media)
            && *kept == stamp
        {
            return hash.clone();
        }
        let path = media.to_owned();
        let hash = match tokio::task::spawn_blocking(move || {
            #[expect(clippy::disallowed_methods, reason = "inside spawn_blocking")]
            let hash = opensubtitles::movie_hash(&path);
            hash
        })
        .await
        {
            Ok(Ok(hash)) => hash,
            Ok(Err(e)) => {
                tracing::warn!(media = %media.display(), error = %e, "cannot hash a media file for a subtitle search");
                return None;
            }
            Err(_) => return None,
        };
        let mut hashes = self.hashes.lock();
        if hashes.len() >= MAX_HASHES {
            hashes.clear();
        }
        hashes.insert(media.to_owned(), (stamp, hash.clone()));
        hash
    }

    /// Download result `result` (`opensubtitles:5338574`) of a search for
    /// item `id`, as `who`, from the site that found it.
    pub async fn download(
        &self,
        id: &MediaId,
        result: &str,
        who: &Asker,
    ) -> Result<SubtitleDownloaded, DownloadError> {
        self.download_by(id, result, By::of(who)).await
    }

    /// [`SubtitleDownloads::download`] for a paired server's user (P8-07):
    /// counted under the pair's daily limit, and recorded as the pair's.
    pub async fn download_for_pair(
        &self,
        id: &MediaId,
        result: &str,
        who: &PairAsker,
    ) -> Result<SubtitleDownloaded, DownloadError> {
        self.download_by(id, result, By::pair(who)).await
    }

    /// [`SubtitleDownloads::download`] by `who`.
    async fn download_by(
        &self,
        id: &MediaId,
        result: &str,
        who: By,
    ) -> Result<SubtitleDownloaded, DownloadError> {
        let live = self.live()?;
        let not_offered = || DownloadError::NotFound("a search result for this item; search again");
        let (source, site_id) = result
            .split_once(':')
            .and_then(|(source, site_id)| Some((Source::of(source)?, site_id)))
            .filter(|(_, site_id)| !site_id.is_empty())
            .ok_or_else(|| {
                DownloadError::InvalidInput(format!(
                    "{result:?} is not a search result's id, such as opensubtitles:5338574"
                ))
            })?;
        let Some((site, _)) = live
            .sites
            .iter()
            .find(|(_, settings)| settings.source() == source)
        else {
            return Err(not_offered());
        };
        self.check_visible(id).await?;
        // The downloader's limit, held from its check to its count; then
        // the site's, one download at a time.
        let held_limit = self.limits.lock(&who.key).await;
        let one = site.downloading.clone().lock_owned().await;
        let principal = who.key.clone();
        let limit = who.limit(&live);
        let kept = self
            .store
            .subtitle_download_of(&id.to_string(), source.id(), site_id)
            .await?;
        // Kept, but its file gone (a backup restored without the files,
        // whose rows a start held): downloaded again below, as a new one,
        // its row replacing this one once kept. Not if the file cannot be
        // told about: that answers with the row, as before.
        let (kept, lost) = match kept {
            Some(row)
                if matches!(
                    tokio::fs::try_exists(file_of(&self.dir, &row)).await,
                    Ok(false)
                ) =>
            {
                (None, Some(row))
            }
            kept => (kept, None),
        };
        if let Some(row) = kept {
            self.give_back(std::slice::from_ref(&row)).await?;
            // Kept already: the site is not asked, and a user here is not
            // counted. A pair's is, under its limit: its server counts it
            // under its user, as it cannot tell it from a new one, and the
            // two count the same.
            let user_remaining = if who.pair {
                let used = self.check_may_download(&who, limit).await?;
                self.store
                    .log_subtitle_download(&who.key, &who.name, KEPT_AGAIN)
                    .await?;
                remaining(limit, used + 1)
            } else {
                self.user_remaining(&principal, limit).await?
            };
            return self.answer(&row, &who, None, user_remaining).await;
        }
        let offer = self.offered(id, source, site_id).ok_or_else(not_offered)?;
        let used = self.check_may_download(&who, limit).await?;
        let account = *site.account.lock();
        let now = self.store.now();
        let (uncertain, mine) = site.uncertain(&who.key, now);
        if who.pair && kept_for_own_users(account, uncertain, mine, now) {
            return Err(DownloadError::QuotaExhausted {
                whose: who.quota_of(),
                resets_at: account.and_then(|a| a.resets_at),
                site: None,
            });
        }
        let media = self.catalog.media_path(id).await?;
        // Found by the hash of the file as it was searched: not a match
        // for a file put in its place since.
        let hash_match = still_hashed(&offer, &media).await;
        // The row's id, chosen before the site is asked: what the download
        // is counted as until its row is written. A held row's own, when it
        // is downloaded again: its file keeps its name. Its volume may only
        // be not mounted; the new file is then written beneath the mount
        // point, and once the volume is back the original is there under
        // the same name, which the row still names, so nothing is lost or
        // swept. Its timing stays too: the file is the same result's.
        let download_id = lost.as_ref().map_or_else(
            || uuid::Uuid::new_v4().simple().to_string(),
            |r| r.id.clone(),
        );
        let (got, account_remaining) = match &site.client {
            Client::OpenSubtitles(client) => {
                let file_id = offer.fetch.parse().map_err(|_| not_offered())?;
                // A format the server reads is taken as it is; any other is
                // asked for as SRT, which the site converts it to.
                let as_srt = !offer
                    .format
                    .as_deref()
                    .is_some_and(|f| matches!(f, "srt" | "ass" | "ssa" | "vtt"));
                // The grant spends the download: what the site says of the
                // account is kept as it answers, before the file is
                // fetched (Z8-05), and a request cancelled once its ask
                // went out and before it is answered is counted as spent;
                // so is one the site failed on or did not answer in time,
                // or answered with what does not read, which it may have
                // processed all the same. Counted from the moment the ask
                // goes out: a wait for its turn, or a sign-in that fails
                // or times out, asked the site for no download.
                client
                    .sign_in()
                    .await
                    .map_err(|e| DownloadError::of_site(source, e))?;
                let mut asking = Asks {
                    site,
                    by: &who.key,
                    store: &self.store,
                    asking: None,
                };
                let granted = client
                    .grant(file_id, as_srt.then_some("srt"), &mut asking)
                    .await;
                drop(asking);
                let granted = match granted {
                    Ok(granted) => granted,
                    Err(e) => {
                        if let SiteError::QuotaExhausted { resets_at } = e {
                            site.said(AccountSaid {
                                used: None,
                                remaining: 0,
                                resets_at,
                                at: self.store.now(),
                            });
                        }
                        return Err(DownloadError::of_site(source, e));
                    }
                };
                if let Some(remaining) = granted.remaining {
                    site.said(AccountSaid {
                        used: granted.requests,
                        remaining,
                        resets_at: granted.resets_at,
                        at: self.store.now(),
                    });
                }
                // Spent, though its file never comes.
                self.spent.add(&who.key, &download_id, self.store.now());
                let bytes = client
                    .fetch_granted(&granted)
                    .await
                    .map_err(|e| DownloadError::of_site(source, e))?;
                (bytes, granted.remaining)
            }
            Client::SubDl(site) => {
                let got = site
                    .download(&offer.fetch)
                    .await
                    .map_err(|e| DownloadError::of_site(source, e))?;
                self.spent.add(&who.key, &download_id, self.store.now());
                (got, None)
            }
        };
        // SubDL's file may be an archive: the episode's (or the one)
        // subtitle in it is taken.
        let from_archive = matches!(site.client, Client::SubDl(_));
        let episode = offer.episode;
        let kept = tokio::task::spawn_blocking(move || {
            if from_archive && subtitle_file::is_archive(&got) {
                subtitle_file::keep(&subtitle_file::unpack(&got, episode)?)
            } else {
                subtitle_file::keep(&got)
            }
        })
        .await
        .map_err(|e| DownloadError::Io(format!("cannot read the downloaded file: {e}")))?
        .map_err(not_kept)?;
        // Still the file the search hashed, now its download is kept: one
        // replaced while it was fetched is not matched, and is synced.
        let hash_match = hash_match && still_hashed(&offer, &media).await;
        let row = DownloadRow {
            id: download_id,
            media_id: id.to_string(),
            media_path: media.display().to_string(),
            source: source.id().into(),
            file_id: offer.site_id.clone(),
            language: offer.language.clone(),
            release: offer.release.chars().take(300).collect(),
            format: kept.extension().into(),
            hearing_impaired: offer.hearing_impaired,
            forced: offer.forced,
            origin: origin_text(offer.origin).into(),
            hash_match,
            downloaded_by: principal.clone(),
            downloaded_name: who.name.clone(),
            downloaded_at: self.store.now(),
        };
        let file_hold = self.files.lock(&row.media_path).await;
        // The file and the row on a task of their own: a request cancelled
        // from here on leaves them both, counted, or neither.
        let finishing = Finishing {
            store: self.store.clone(),
            prober: self.prober.clone(),
            dir: self.dir.clone(),
            media: media.clone(),
            row: row.clone(),
            replacing: lost.as_ref().map(|r| r.id.clone()),
            bytes: kept.bytes,
            limit: held_limit,
            one,
            file_hold,
            spent: self.spent.clone(),
            sync: (!row.hash_match).then(|| (id.clone(), self.timings.clone())),
            #[cfg(any(test, feature = "test-support"))]
            holds: self.holds.clone(),
        };
        tokio::spawn(finish(finishing))
            .await
            .map_err(|e| DownloadError::Io(format!("the subtitle was not kept: {e}")))??;
        if let Some(lost) = &lost {
            self.held.lock().remove(&lost.id);
        }
        tracing::info!(
            %id,
            %source,
            result = %offer.result_id(),
            download = %row.id,
            encoding = kept.encoding,
            cues = kept.cues,
            hash_match = row.hash_match,
            by = %who.name,
            "downloaded a subtitle"
        );
        let user_remaining = remaining(limit, used + 1);
        self.answer(&row, &who, account_remaining, user_remaining)
            .await
    }

    /// Whether `who` may download one more now, under a daily limit of
    /// `limit`: not if an admin took it from them, nor past the limit. How
    /// many they downloaded in the day.
    async fn check_may_download(&self, who: &By, limit: u32) -> Result<usize, DownloadError> {
        if !self.store.may_download_subtitles(&who.key).await? {
            return Err(DownloadError::NotAllowed(who.denied()));
        }
        let today = self.today(&who.key).await?;
        if limit > 0 && today.len() >= limit as usize {
            return Err(DownloadError::QuotaExhausted {
                whose: who.quota_of(),
                resets_at: today.first().map(|at| at + DAY_SECS),
                site: None,
            });
        }
        Ok(today.len())
    }

    /// Hold `principal`'s daily limit here, a user here downloading a
    /// subtitle of a paired server's item (P8-07): checked now, as this
    /// server's own limit per user applies first, and held while the
    /// paired server is asked, until the download is counted
    /// ([`Elsewhere::downloaded`]) or the hold dropped. This server needs
    /// no site of its own for it: the pair's are asked.
    pub(crate) async fn elsewhere(
        &self,
        principal: &str,
        name: &str,
    ) -> Result<Elsewhere, DownloadError> {
        let who = By::elsewhere(principal, name);
        let held = self.limits.lock(principal).await;
        let limit = who.limit(&self.live.lock());
        let used = self.check_may_download(&who, limit).await?;
        Ok(Elsewhere {
            store: self.store.clone(),
            _held: held,
            who,
            limit,
            used,
        })
    }

    /// The day's downloads, each site's and each user's, for the admin:
    /// each user's and pair's as their daily limit counts them
    /// ([`SubtitleDownloads::today`]), the kept and those the site spent
    /// that are not kept yet.
    pub async fn usage(&self) -> Result<Usage, StoreError> {
        let live = self.live.lock().clone();
        let log = self.store.subtitle_download_log().await?;
        let spent = self.spent.counts(self.store.now());
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        let sites = live
            .sites
            .iter()
            .map(|(site, settings)| {
                let source = settings.source();
                SiteUsage {
                    source,
                    downloads: count(log.iter().filter(|l| l.source == source.id()).count()),
                    account: *site.account.lock(),
                }
            })
            .collect();
        // In the order each first downloaded, for a stable sort below.
        let mut users: Vec<UserUsage> = Vec::new();
        let mut pairs: Vec<PairUsage> = Vec::new();
        let mut user_at: HashMap<&str, usize> = HashMap::new();
        let mut pair_at: HashMap<&str, usize> = HashMap::new();
        // Each kept download, by who and their name then; then each
        // downloader's spent ones, which have no name.
        let kept = log
            .iter()
            .map(|l| (l.principal.as_str(), l.name.as_str(), 1));
        let spent = spent.iter().map(|(key, n)| (key.as_str(), "", count(*n)));
        for (principal, logged_name, n) in kept.chain(spent) {
            // A pair's users' downloads are one row, the pair's (P8-07).
            let (downloads, name) = match principal.strip_prefix(PAIR_KEY) {
                Some(server_id) => {
                    let at = *pair_at.entry(server_id).or_insert_with(|| {
                        pairs.push(PairUsage {
                            server_id: server_id.to_owned(),
                            name: String::new(),
                            downloads: 0,
                            remaining: None,
                        });
                        pairs.len() - 1
                    });
                    let pair = &mut pairs[at];
                    (&mut pair.downloads, &mut pair.name)
                }
                None => {
                    let at = *user_at.entry(principal).or_insert_with(|| {
                        users.push(UserUsage {
                            principal: principal.to_owned(),
                            name: String::new(),
                            downloads: 0,
                            remaining: None,
                        });
                        users.len() - 1
                    });
                    let user = &mut users[at];
                    (&mut user.downloads, &mut user.name)
                }
            };
            *downloads += n;
            if !logged_name.is_empty() {
                *name = logged_name.to_owned();
            }
        }
        let limit = live.daily_limit_per_user;
        for user in &mut users {
            user.remaining = (limit > 0).then(|| limit.saturating_sub(user.downloads));
        }
        // Stable: of the same count, who downloaded first comes first.
        users.sort_by_key(|u| std::cmp::Reverse(u.downloads));
        let per_peer = live.daily_limit_per_peer;
        for pair in &mut pairs {
            pair.remaining = (per_peer > 0).then(|| per_peer.saturating_sub(pair.downloads));
        }
        pairs.sort_by_key(|p| std::cmp::Reverse(p.downloads));
        Ok(Usage {
            sites,
            daily_limit_per_user: limit,
            users,
            daily_limit_per_peer: per_peer,
            pairs,
        })
    }

    /// The downloads `principal` has left today, under a limit of `limit`.
    /// [`remaining`] where the count is known.
    async fn user_remaining(&self, principal: &str, limit: u32) -> Result<Option<u32>, StoreError> {
        if limit == 0 {
            return Ok(None);
        }
        let today = self.today(principal).await?.len();
        Ok(Some(limit.saturating_sub(today as u32)))
    }

    /// When each of `key`'s downloads of the day was: those kept, and
    /// those the site spent that are not kept ([`Spent`]), oldest first.
    async fn today(&self, key: &str) -> Result<Vec<i64>, StoreError> {
        let mut today = self.store.subtitle_downloads_today(key).await?;
        today.extend(self.spent.of(key, self.store.now()));
        today.sort_unstable();
        Ok(today)
    }

    /// The reply to a download of `row`: its track as `who` sees it.
    async fn answer(
        &self,
        row: &DownloadRow,
        who: &By,
        account_remaining: Option<u32>,
        user_remaining: Option<u32>,
    ) -> Result<SubtitleDownloaded, DownloadError> {
        let media = PathBuf::from(&row.media_path);
        let descriptor = describe(&self.prober, &media).await?;
        let file = file_of(&self.dir, row);
        let index = track_index(&descriptor, &file)
            .ok_or(DownloadError::NotFound("the downloaded track"))?;
        let mut subtitle = descriptor.tracks().subtitles.swap_remove(index as usize);
        subtitle.download = Some(wire_for(row, who.admin, &who.key));
        Ok(SubtitleDownloaded {
            track: index,
            subtitle,
            account_remaining,
            user_remaining,
        })
    }

    /// Each subtitle track of `descriptor` (item `id`'s) that was
    /// downloaded, as `actor` sees it, by its place; `None` for the rest.
    pub async fn downloads(
        &self,
        id: &MediaId,
        descriptor: &MediaDescriptor,
        actor: &Actor,
    ) -> Result<Vec<Option<SubtitleDownload>>, StoreError> {
        let rows = self.store.subtitle_downloads(&id.to_string()).await?;
        let by_file: HashMap<PathBuf, &DownloadRow> =
            rows.iter().map(|r| (file_of(&self.dir, r), r)).collect();
        Ok(descriptor
            .subtitles
            .iter()
            .map(|s| match &s.source {
                SubtitleSource::External { path } => by_file.get(path).map(|row| wire(row, actor)),
                SubtitleSource::Embedded { .. } => None,
            })
            .collect())
    }

    /// Remove item `id`'s download `download`, as `actor`; one already
    /// gone is done.
    pub async fn remove(
        &self,
        id: &MediaId,
        download: &str,
        actor: &Actor,
    ) -> Result<(), DownloadError> {
        self.remove_by(id, download, &actor.principal.to_string(), actor.admin)
            .await
    }

    /// [`SubtitleDownloads::remove`] for a paired server's user (P8-07):
    /// what the pair downloaded, any of its users may remove.
    pub async fn remove_for_pair(
        &self,
        id: &MediaId,
        download: &str,
        who: &PairAsker,
    ) -> Result<(), DownloadError> {
        self.remove_by(id, download, &who.key(), false).await
    }

    /// [`SubtitleDownloads::remove`] by `principal` (or a pair's key), an
    /// admin or not.
    async fn remove_by(
        &self,
        id: &MediaId,
        download: &str,
        principal: &str,
        admin: bool,
    ) -> Result<(), DownloadError> {
        self.check_removable(id).await?;
        let rows = self.store.subtitle_downloads(&id.to_string()).await?;
        let Some(row) = rows.into_iter().find(|r| r.id == download) else {
            return Ok(());
        };
        let principal = principal.to_owned();
        if !admin && row.downloaded_by != principal {
            return Err(DownloadError::NotAllowed(
                "only who downloaded it, or an admin, may remove it",
            ));
        }
        let file = file_of(&self.dir, &row);
        let hold = self.files.lock(&row.media_path).await;
        let (store, prober, dir) = (self.store.clone(), self.prober.clone(), self.dir.clone());
        let (media, removing, by) = (
            PathBuf::from(&row.media_path),
            row.id.clone(),
            principal.clone(),
        );
        // The row and the file's downloads on work of their own, as a
        // keeping is: a request cancelled meanwhile leaves the file given
        // what the removal left.
        tokio::spawn(async move {
            let _hold = hold;
            if let Some((_, left)) = store.remove_subtitle_download(&removing, &by).await? {
                give(&prober, &dir, &media, left).await;
            }
            Ok::<(), StoreError>(())
        })
        .await
        .map_err(|e| DownloadError::Io(format!("the subtitle was not removed: {e}")))??;
        if let Err(e) = self.timings.forget(&file).await {
            tracing::warn!(%id, error = %e, "cannot forget a removed subtitle's timing");
        }
        match tokio::fs::remove_file(&file).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(DownloadError::Io(format!(
                    "cannot remove the subtitle: {e}"
                )));
            }
        }
        tracing::info!(%id, download = %row.id, by = %principal, "removed a downloaded subtitle");
        Ok(())
    }
}

/// A downloaded file not kept, as the client is told.
fn not_kept(e: FileError) -> DownloadError {
    DownloadError::InvalidInput(format!("the downloaded file was not kept: {e}"))
}

/// What OpenSubtitles is asked for an item: the file's hash, and the
/// item's IMDb or TMDB id (an episode's own, else its show's,
/// `show_imdb` and `show_tmdb`, with the season and episode), or its
/// title and year when it has neither.
fn opensubtitles_query(
    subject: &Subject,
    hash: Option<String>,
    show_imdb: Option<u64>,
    show_tmdb: Option<u64>,
    languages: &[String],
) -> opensubtitles::Query {
    let mut query = opensubtitles::Query {
        moviehash: hash,
        languages: languages.join(","),
        ..opensubtitles::Query::default()
    };
    let (imdb, tmdb) = (subject.imdb, subject.tmdb);
    match &subject.item {
        Item::Movie(movie) => {
            query.imdb_id = imdb;
            query.tmdb_id = tmdb.filter(|_| imdb.is_none());
            if imdb.is_none() && tmdb.is_none() {
                query.query = Some(movie.title.clone());
                query.year = movie.year;
            }
        }
        Item::Episode(episode) => {
            if imdb.is_some() || tmdb.is_some() {
                query.imdb_id = imdb;
                query.tmdb_id = tmdb.filter(|_| imdb.is_none());
            } else {
                query.season_number = Some(episode.season);
                query.episode_number = Some(episode.episode);
                query.parent_imdb_id = show_imdb;
                query.parent_tmdb_id = show_tmdb.filter(|_| show_imdb.is_none());
                if show_imdb.is_none() && show_tmdb.is_none() {
                    query.query = episode.show_title.clone();
                }
            }
        }
        _ => {}
    }
    query
}

/// What SubDL is asked for an item: a film's IMDb or TMDB id, else its
/// title and year; an episode's show's, `show_imdb` and `show_tmdb`
/// (SubDL lists a show's subtitles, not an episode's), else its title,
/// with the season and episode.
fn subdl_query(
    subject: &Subject,
    show_imdb: Option<u64>,
    show_tmdb: Option<u64>,
    languages: &[String],
) -> subdl::Query {
    let codes = dedupe(languages.iter().map(|l| subdl::code_of(l)));
    let mut query = subdl::Query {
        languages: codes.join(","),
        ..subdl::Query::default()
    };
    let imdb = |n: u64| format!("tt{n:07}");
    match &subject.item {
        Item::Movie(movie) => {
            query.kind = "movie";
            query.imdb_id = subject.imdb.map(imdb);
            query.tmdb_id = subject.tmdb.filter(|_| subject.imdb.is_none());
            if subject.imdb.is_none() && subject.tmdb.is_none() {
                query.film_name = Some(movie.title.clone());
                query.year = movie.year;
            }
        }
        Item::Episode(episode) => {
            query.kind = "tv";
            query.season_number = Some(episode.season);
            query.episode_number = Some(episode.episode);
            query.imdb_id = show_imdb.map(imdb);
            query.tmdb_id = show_tmdb.filter(|_| show_imdb.is_none());
            if show_imdb.is_none() && show_tmdb.is_none() {
                query.film_name = episode.show_title.clone();
            }
        }
        _ => {}
    }
    query
}

/// `row` on the wire, for `actor`.
fn wire(row: &DownloadRow, actor: &Actor) -> SubtitleDownload {
    wire_for(row, actor.admin, &actor.principal.to_string())
}

/// `row` on the wire, for `key` (a principal, or a pair's), an admin or
/// not.
fn wire_for(row: &DownloadRow, admin: bool, key: &str) -> SubtitleDownload {
    SubtitleDownload {
        id: row.id.clone(),
        source: row.source.clone(),
        release: row.release.clone(),
        by: row.downloaded_name.clone(),
        at: row.downloaded_at,
        hash_match: row.hash_match,
        origin: match row.origin.as_str() {
            "machine_translated" => SubtitleOrigin::MachineTranslated,
            "ai" => SubtitleOrigin::Ai,
            _ => SubtitleOrigin::Human,
        },
        can_remove: admin || row.downloaded_by == key,
    }
}

fn origin_text(origin: SubtitleOrigin) -> &'static str {
    match origin {
        SubtitleOrigin::MachineTranslated => "machine_translated",
        SubtitleOrigin::Ai => "ai",
        SubtitleOrigin::Human => "human",
    }
}

/// An offer as a result.
fn result(offer: &Offer, rejected: bool, downloaded: bool) -> SubtitleResult {
    SubtitleResult {
        id: offer.result_id(),
        source: offer.source.id().into(),
        release: offer.release.clone(),
        language: offer.language.clone(),
        format: offer.format.clone(),
        fps_milli: offer
            .fps
            .map(|f| (f * 1000.0).round().clamp(0.0, 1e6) as u32),
        downloads: offer.downloads.unwrap_or(0),
        rating: offer
            .rating
            .filter(|r| *r > 0.0)
            .map(|r| (r * 10.0).round() as u8),
        hearing_impaired: offer.hearing_impaired,
        forced: offer.forced,
        origin: offer.origin,
        hash_match: offer.hash_match,
        rejected,
        downloaded,
    }
}

/// Best first for a user who wants `wanted`: removed ones last;
/// machine-translated and AI-made after people's; found by the hash
/// first; then as their forced and SDH preferences say (forced first, as
/// a forced subtitle is the further from the whole dialogue); then by
/// rating, then downloads. A site that gives neither (SubDL) ranks its
/// results after those that were rated or downloaded, in its own order;
/// the sort keeps the order the sites were asked in for the rest.
///
/// "Only" and "Avoid" (only without) leave results out rather than order
/// them, a hash match too. SubDL's results are never SDH nor forced.
fn order(results: &mut Vec<SubtitleResult>, wanted: &SubtitlePreferences) {
    results.retain(|r| {
        let sdh = match wanted.sdh {
            SdhPreference::Only => r.hearing_impaired,
            SdhPreference::Avoid => !r.hearing_impaired,
            SdhPreference::Prefer | SdhPreference::Accept => true,
        };
        let forced = match wanted.forced {
            ForcedPreference::Only => r.forced,
            ForcedPreference::Avoid => !r.forced,
            ForcedPreference::Prefer | ForcedPreference::Accept => true,
        };
        sdh && forced
    });
    results.sort_by_key(|r| {
        // False sorts first: what the preference puts before the rest.
        let sdh_later = match wanted.sdh {
            SdhPreference::Prefer => !r.hearing_impaired,
            _ => r.hearing_impaired,
        };
        let forced_later = match wanted.forced {
            ForcedPreference::Prefer => !r.forced,
            _ => r.forced,
        };
        (
            r.rejected,
            r.origin != SubtitleOrigin::Human,
            !r.hash_match,
            forced_later,
            sdh_later,
            std::cmp::Reverse(r.rating.unwrap_or(0)),
            std::cmp::Reverse(r.downloads),
        )
    });
}

/// `items` with each kept once, in their order.
fn dedupe(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for item in items {
        if !kept.contains(&item) {
            kept.push(item);
        }
    }
    kept
}

/// The format a site's file name says: its extension, if it is one a
/// subtitle has.
fn file_format(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    [
        "srt", "ass", "ssa", "vtt", "sub", "smi", "txt", "mpl", "tmp",
    ]
    .into_iter()
    .find(|known| *known == ext)
}

/// The IMDb and TMDB ids among an item's `external_ids` (`imdb://tt…`,
/// `tmdb://…`), as numbers.
fn site_ids(external_ids: &[String]) -> (Option<u64>, Option<u64>) {
    let number = |prefix: &str| {
        external_ids.iter().find_map(|id| {
            let rest = id.strip_prefix(prefix)?;
            let digits = rest.strip_prefix("tt").unwrap_or(rest);
            digits.parse::<u64>().ok().filter(|n| *n > 0)
        })
    };
    (number("imdb://"), number("tmdb://"))
}

/// A language as the server names it: `en`, `pt-br`. Anything else is
/// refused.
pub fn language_code(language: &str) -> Result<String, DownloadError> {
    let code = language.trim().to_ascii_lowercase();
    let (primary, region) = match code.split_once('-') {
        Some((p, r)) => (p, Some(r)),
        None => (code.as_str(), None),
    };
    let letters = |s: &str, n: std::ops::RangeInclusive<usize>| {
        n.contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric())
    };
    if letters(primary, 2..=3)
        && primary.bytes().all(|b| b.is_ascii_alphabetic())
        && region.is_none_or(|r| letters(r, 2..=4))
    {
        Ok(code)
    } else {
        Err(DownloadError::InvalidInput(format!(
            "{language:?} is not a language code such as en or pt-BR"
        )))
    }
}

/// The language a track says: the primary subtag, `pt` of `pt-BR`, which
/// track preferences match.
fn primary_language(language: &str) -> String {
    language
        .split('-')
        .next()
        .unwrap_or(language)
        .to_ascii_lowercase()
}

/// Where `file` is among `descriptor`'s subtitles.
fn track_index(descriptor: &MediaDescriptor, file: &Path) -> Option<u32> {
    descriptor
        .subtitles
        .iter()
        .position(|s| matches!(&s.source, SubtitleSource::External { path } if path == file))
        .map(|i| i as u32)
}

/// `bytes` at `path`, written aside and renamed over it.
async fn write_into_place(path: &Path, bytes: &[u8]) -> Result<(), DownloadError> {
    let failed = |e: std::io::Error| DownloadError::Io(format!("cannot keep the subtitle: {e}"));
    let partial = path.with_extension("partial");
    crate::files::write_synced(&partial, bytes)
        .await
        .map_err(failed)?;
    tokio::fs::rename(&partial, path).await.map_err(failed)
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests;
