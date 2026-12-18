//! Watch state sync with each linked user's Plex account (PX-04, P3-12).
//!
//! Every user with a Plex link ([`crate::plex_accounts`]) has their own
//! runs: their Spoolframe state against their own account's on each Plex
//! server their libraries come from. Each run reads both sides whole and
//! plans per item; little is kept between runs but what Plex listed at
//! the last one (the baseline, kept in the database), so a missed run or
//! a Plex outage loses nothing.
//!
//! Each person says which way their state syncs on each Plex server
//! (P9-12; Both until they choose): `from Plex` only takes Plex's state,
//! `to Plex` only sends Spoolframe's, `off` does neither, and `both` is
//! PX-04's rules: the newer side wins, by Plex's `lastViewedAt` against
//! the row's `updated_at`. A pull keeps Plex's timestamp, so the next run
//! finds both sides equal and does nothing: no ping-pong. A source only
//! takes part or is left out ("Exclude from Plex sync", the config's
//! `sync = "off"`).

use futures_util::stream::{self, StreamExt};
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use spoolframe_admin_api::{PlexSyncRun, SyncDirection};
use spoolframe_catalog::CatalogError;
use spoolframe_plex::{PlexCatalog, PlexWatch};
use spoolframe_types::{LibraryKind, MediaId, MediaKind, Namespace};

use crate::catalog::{Composite, LiveCatalog, PlexSource, Synced, ids};
use crate::plex_accounts::{AccountLink, Link, PlexAccounts};
use crate::principal::Principal;
use crate::store::StoreError;
use crate::store::ids::PlexServerId;
use crate::store::plex_baselines::{ListedState, PlexBaseline, PlexSyncLink};
use crate::store::users::LocalUserId;
use crate::store::watch::{WatchRow, WatchUpdate};
use crate::watch::WatchChange;

/// The most section lookups a sync asks one PMS at once: the user's own
/// server, so a modest load.
const SECTION_LOOKUPS: usize = 8;

/// Positions this close count as the same: a client reports every few
/// seconds, and Plex rounds.
const SAME_POSITION_MS: u64 = 30_000;

/// The most items one run takes as marked unwatched in Plex, each
/// confirmed by its key: more wait for the next runs, so a listing gone
/// wrong in a way the reads by key did not catch clears this much at a
/// time, and a season unwatched at once still all arrives.
const MAX_CLEARED: usize = 20;

/// Watched, with no offset and no time of Plex's: as a baseline keeps an
/// item Plex was told was watched (a scrobble leaves no offset), or a
/// clear not made of an item it has no state for.
const TOLD_WATCHED: ListedState = ListedState {
    watched: true,
    position_ms: None,
    plex_at: None,
};

/// How long after a Spoolframe change the sync waits, so a burst of
/// progress reports is one run.
const SETTLE: Duration = Duration::from_secs(5);

/// The least time between a run and the next one a Spoolframe change
/// asks for. A run reads all of Plex's watch state, and during a playback
/// progress changes every few seconds.
const CHANGE_INTERVAL: Duration = Duration::from_secs(60);

/// Why the sync's tasks read the whole catalog (P9-12).
const WHOLE_CATALOG: &str = "Plex watch sync matches every library's state";

/// One side's state of one item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct State {
    watched: bool,
    /// A resume position worth keeping.
    position_ms: Option<u64>,
    /// When it changed, Unix seconds.
    at: i64,
}

impl State {
    fn same(&self, other: &State) -> bool {
        match (self.position_ms, other.position_ms) {
            // A rewatch in progress may be "watched" on one side only.
            (Some(a), Some(b)) => a.abs_diff(b) <= SAME_POSITION_MS,
            (None, None) => self.watched == other.watched,
            _ => false,
        }
    }

    /// Watched here at about the position `there` holds as progress, not
    /// watched: a play finished here that Plex has only as where it
    /// stopped. Marking unwatched in Plex clears its position, so this is
    /// not that.
    fn finished_over(&self, there: &State) -> bool {
        self.watched
            && !there.watched
            && matches!(
                (self.position_ms, there.position_ms),
                (Some(a), Some(b)) if a.abs_diff(b) <= SAME_POSITION_MS
            )
    }
}

/// What one run does to one item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Take Plex's state.
    Pull {
        id: MediaId,
    },
    PushWatched {
        id: MediaId,
    },
    PushUnwatched {
        id: MediaId,
    },
    PushPosition {
        id: MediaId,
        position_ms: u64,
    },
    /// Marked unwatched in Plex: unwatched here, with no position.
    Clear {
        id: MediaId,
    },
}

/// What Plex listed on one server at a user's last run, and when the rows
/// that run planned from were read (Unix seconds). Plex lists only what
/// was watched or started, so an item marked unwatched there is no longer
/// listed. Kept in the database ([`PlexBaseline`]), so a run after a
/// restart is like any other. A clear not made is kept as listed: a
/// later run clears it, rather than sending it back. So is what Plex was
/// told it has, as told (`told`): until a listing shows it, Plex may not
/// have kept it, and it is sent again rather than cleared.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listed {
    pub at: i64,
    pub ids: HashSet<MediaId>,
    /// When what this account lists began to be known, if before it was
    /// not (Unix seconds): the first run of a user from before baselines
    /// were kept. A state here older than that, which Plex lacks, may be
    /// one Plex was told to forget before then; it is not sent where
    /// Plex's state is taken too, until it changes here. `None` for a
    /// link made since: nothing was listed before it.
    pub since: Option<i64>,
    /// Of `ids`, those kept only from a push Plex acknowledged, which no
    /// listing has shown since (no time of Plex's). Plex may not have
    /// kept the push: their absence from a listing is no unwatch there.
    pub told: HashSet<MediaId>,
}

impl Listed {
    /// As `baseline` keeps it.
    fn kept(baseline: &PlexBaseline) -> Self {
        let parsed = |(id, state): (&String, &ListedState)| Some((id.parse().ok()?, *state));
        let items: Vec<(MediaId, ListedState)> = baseline.items.iter().filter_map(parsed).collect();
        Self {
            at: baseline.read_at,
            told: items
                .iter()
                .filter(|(_, state)| state.plex_at.is_none())
                .map(|(id, _)| id.clone())
                .collect(),
            ids: items.into_iter().map(|(id, _)| id).collect(),
            since: baseline.held_before,
        }
    }

    /// Whether `id`, which Plex no longer lists, was marked unwatched
    /// there: it was listed at the last run, and `here` has not changed
    /// since. Gone from Plex is not this: its library is not found, and
    /// nothing is done to it. Nor is a push no listing has shown yet.
    fn cleared(&self, id: &MediaId, here: &State) -> bool {
        self.ids.contains(id) && !self.told.contains(id) && here.at < self.at
    }
}

impl Action {
    /// The item it is of.
    fn id(&self) -> &MediaId {
        match self {
            Action::Pull { id }
            | Action::PushWatched { id }
            | Action::PushUnwatched { id }
            | Action::PushPosition { id, .. }
            | Action::Clear { id } => id,
        }
    }
}

/// One run's plan for one Plex server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    pub actions: Vec<Action>,
    /// Items that take part and are left as they are: the same on both
    /// sides, or held back by their library's direction.
    pub skipped: u32,
}

/// The Spoolframe side of an item, or `None` when it has nothing to say:
/// no row, or only a few seconds of trying the file.
fn ours(row: &WatchRow, started_ms: u64) -> Option<State> {
    let position = row.position_ms.and_then(|p| u64::try_from(p).ok());
    let started = position.filter(|&p| p >= started_ms);
    if !row.watched && position.is_some() && started.is_none() {
        return None;
    }
    Some(State {
        watched: row.watched,
        position_ms: started,
        at: row.updated_at,
    })
}

fn theirs(watch: &PlexWatch) -> State {
    State {
        watched: watch.watched,
        position_ms: watch.position_ms,
        at: watch.last_viewed_at.unwrap_or(0),
    }
}

/// The Spoolframe state, sent to Plex.
fn push(id: &MediaId, state: State, plex: Option<&State>) -> Option<Action> {
    match (state.watched, state.position_ms) {
        // Plex has it watched already: a scrobble would only add a play
        // to its history, at every run.
        (true, _) if plex.is_some_and(|p| p.watched) => None,
        // Finished here: the row keeps where it finished, but Plex is told
        // it was watched. Sent as progress, Plex would keep it in progress
        // when its own threshold is past the credits.
        (true, _) => Some(Action::PushWatched { id: id.clone() }),
        (false, Some(position_ms)) => Some(Action::PushPosition {
            id: id.clone(),
            position_ms,
        }),
        // Marked unwatched here: only worth sending if Plex has something.
        (false, None) if plex.is_some() => Some(Action::PushUnwatched { id: id.clone() }),
        (false, None) => None,
    }
}

/// What `id`'s key holds in Plex now, for the account: as Plex listed it
/// (`listed`), or read by the key. `None` when the key is gone, or is
/// another kind's now.
async fn held_by_key(
    plex: &PlexCatalog,
    id: &MediaId,
    listed: Option<&PlexWatch>,
) -> Result<Option<PlexWatch>, CatalogError> {
    if let Some(w) = listed {
        return Ok(Some(w.clone()));
    }
    match plex.watch_state(id).await {
        Ok(w) => Ok(Some(w)),
        Err(CatalogError::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Whether the item Plex has under a key, with the ids `there`, is the
/// one a state here was saved for, with the ids `saved_for`: they share
/// one, as [`crate::watch::Watch::relink`] judges. A state saved with
/// none, or an item Plex gives none, cannot say: it is; unless the key
/// was found to hold another item at an earlier run (`strange`: the ids
/// the state had then, which a pull of the item at its new key may since
/// have taken with it). Then only a shared id will do.
fn same_item(
    saved_for: &[spoolframe_types::ExternalId],
    strange: Option<&[spoolframe_types::ExternalId]>,
    there: &[spoolframe_types::ExternalId],
) -> bool {
    match strange {
        Some(before) => share_an_id(saved_for, there) || share_an_id(before, there),
        None => saved_for.is_empty() || there.is_empty() || share_an_id(saved_for, there),
    }
}

/// Whether the items gone from Plex's listing since the last run
/// (`candidates`) are more likely a listing gone wrong than a person
/// unwatching them: Plex, asked for each by its key, did not confirm most
/// of them unwatched (`unconfirmed`: still watched or started, another
/// item's now, or no answer). Then none is taken as unwatched that run.
fn listing_collapsed(candidates: usize, unconfirmed: usize) -> bool {
    unconfirmed * 2 > candidates
}

/// `action`'s line in the report, and whether it is a pull (written
/// here) rather than a push.
fn described(
    server: &str,
    action: &Action,
    listed: &HashMap<&MediaId, &PlexWatch>,
) -> (String, bool) {
    let qualified = |id: &MediaId| ids::media(server, id.clone());
    match action {
        Action::Pull { id } => {
            let w = listed[id];
            let state = match (w.watched, w.position_ms) {
                (_, Some(p)) => format!("at {}", clock(p)),
                (true, None) => "watched".to_owned(),
                (false, None) => "unwatched".to_owned(),
            };
            (format!("{}: {state}", w.title), true)
        }
        Action::PushWatched { id } => (format!("{}: watched", qualified(id)), false),
        Action::PushUnwatched { id } => (format!("{}: unwatched", qualified(id)), false),
        Action::PushPosition { id, position_ms } => (
            format!("{}: at {}", qualified(id), clock(*position_ms)),
            false,
        ),
        Action::Clear { id } => (format!("{}: unwatched", qualified(id)), true),
    }
}

/// Whether `a` and `b` have an id in common, a legacy agent's id counting
/// as its current form: an item moved off the legacy agents is the item
/// its state was saved for.
fn share_an_id(a: &[spoolframe_types::ExternalId], b: &[spoolframe_types::ExternalId]) -> bool {
    let a: HashSet<String> = a
        .iter()
        .map(|id| spoolframe_plex::normalized_guid(id.as_str()))
        .collect();
    b.iter()
        .any(|id| a.contains(&spoolframe_plex::normalized_guid(id.as_str())))
}

/// Whether `id` takes part at all: a Plex movie or episode. A paired
/// server's item (`fed:`, P8-03) never does: its progress is the user's
/// on this server alone, and goes to no Plex account.
fn synced_kind(id: &MediaId) -> bool {
    id.namespace() == Namespace::Plex && matches!(id.kind(), MediaKind::Movie | MediaKind::Episode)
}

fn started_ms(started: Duration) -> u64 {
    u64::try_from(started.as_millis()).unwrap_or(u64::MAX)
}

/// The rows with something to say that Plex does not list: Spoolframe's
/// alone, whose library has to be looked up before anything is sent.
pub fn only_here(rows: &[WatchRow], plex: &[PlexWatch], started: Duration) -> Vec<MediaId> {
    let listed: HashSet<&MediaId> = plex.iter().map(|w| &w.id).collect();
    rows.iter()
        .filter(|row| ours(row, started_ms(started)).is_some())
        .map(|row| row.media_id.clone())
        .filter(|id| synced_kind(id) && !listed.contains(id))
        .collect()
}

/// Plan one run for one Plex server: `rows` are the user's state of that
/// server's items and `plex` their account's there, with the same IDs;
/// `direction` says which way each item's library syncs.
pub fn plan(
    rows: &[WatchRow],
    plex: &[PlexWatch],
    before: &Listed,
    started: Duration,
    direction: impl Fn(&MediaId) -> SyncDirection,
) -> Plan {
    let started_ms = started_ms(started);
    let ours: HashMap<MediaId, State> = rows
        .iter()
        .filter_map(|row| {
            let id = row.media_id.clone();
            synced_kind(&id).then(|| Some((id, ours(row, started_ms)?)))?
        })
        .collect();
    let theirs: HashMap<&MediaId, State> = plex.iter().map(|w| (&w.id, theirs(w))).collect();

    // In a stable order, for the report and the tests.
    let ids: BTreeMap<String, &MediaId> = ours
        .keys()
        .chain(theirs.keys().copied())
        .map(|id| (id.to_string(), id))
        .collect();
    let mut plan = Plan::default();
    for (_, id) in ids {
        let way = direction(id);
        if way == SyncDirection::Off {
            continue;
        }
        let action = match (ours.get(id), theirs.get(id)) {
            (None, Some(_)) => way.pulls().then(|| Action::Pull { id: id.clone() }),
            (Some(here), None) if way.pulls() && before.cleared(id, here) => {
                Some(Action::Clear { id: id.clone() })
            }
            (Some(here), None)
                if way.pulls() && before.since.is_some_and(|since| here.at < since) =>
            {
                None
            }
            (Some(here), None) => push(id, *here, None).filter(|_| way.pushes()),
            // Never pulled, whichever side is newer: 0.21.1 pushed a finish
            // here as progress, and Plex dates that position at the push,
            // after the finish. Pulled, the finish would come back as
            // unwatched and in progress.
            (Some(here), Some(there)) if here.finished_over(there) => {
                way.pushes().then(|| Action::PushWatched { id: id.clone() })
            }
            (Some(here), Some(there)) if here.same(there) => None,
            (Some(here), Some(there)) if there.at > here.at => {
                way.pulls().then(|| Action::Pull { id: id.clone() })
            }
            (Some(here), Some(there)) => push(id, *here, Some(there)).filter(|_| way.pushes()),
            (None, None) => None,
        };
        match action {
            Some(action) => plan.actions.push(action),
            None => plan.skipped += 1,
        }
    }
    plan
}

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("Plex: {0}")]
    Plex(#[from] CatalogError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("cannot read the Plex link: {0}")]
    Link(#[from] std::io::Error),
    #[error("not linked to a Plex account")]
    NotLinked,
}

/// What a run did, or would do, one line per item.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub pulled: Vec<String>,
    pub pushed: Vec<String>,
    pub failed: Vec<String>,
    pub skipped: u32,
    /// The libraries synced.
    pub libraries: u32,
    /// What was skipped whole: "Cabin movies skipped: Cabin can't be
    /// reached".
    pub notes: Vec<String>,
}

impl Report {
    fn run(&self, at: i64) -> PlexSyncRun {
        let count = |v: &Vec<String>| u32::try_from(v.len()).unwrap_or(u32::MAX);
        PlexSyncRun {
            at,
            libraries: self.libraries,
            pulled: count(&self.pulled),
            pushed: count(&self.pushed),
            skipped: self.skipped,
            failed: count(&self.failed),
            notes: self.notes.clone(),
        }
    }
}

/// One user's runs.
#[derive(Debug, Default)]
struct UserRuns {
    /// One run at a time.
    running: tokio::sync::Mutex<()>,
    last: Mutex<Option<PlexSyncRun>>,
    /// Which of the user's links the sync is following, counted up at
    /// each link made or removed: a run under an earlier one stops
    /// writing and keeps nothing it learned (`last`, the server tokens).
    /// The baseline has its own, in the database ([`PlexSyncLink`]).
    generation: std::sync::atomic::AtomicU64,
}

impl UserRuns {
    fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The link changed: a run still going under the one before stops
    /// and keeps nothing.
    fn relinked(&self) {
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The user's rows a run plans from, the external ids each is kept with,
/// and when they were read (Unix seconds).
#[derive(Clone, Copy)]
struct Read<'a> {
    rows: &'a [WatchRow],
    ids: &'a HashMap<MediaId, Vec<spoolframe_types::ExternalId>>,
    at: i64,
    /// The link the run began under as the baselines follow it.
    stored: PlexSyncLink,
    /// The link generation the run began under ([`UserRuns::generation`]).
    generation: u64,
}

/// A user's account on one server, ready to read and write.
struct OnServer {
    plex: PlexCatalog,
    /// The movie and show sections synced, each with its direction.
    sections: HashMap<String, SyncDirection>,
    /// The libraries, for notes.
    libraries: Vec<String>,
}

/// The watch rules' threshold for "in progress" a sync judges by.
#[derive(Clone)]
pub enum StartedAfter {
    /// The same for the server's life (tests).
    Fixed(Duration),
    /// The live rules' (`watch.started_after_secs` changes at run time),
    /// read at each run.
    Rules(Arc<crate::watch::Watch>),
}

impl StartedAfter {
    /// The watch state the server runs, when it is the live one's.
    fn watch(&self) -> Option<&Arc<crate::watch::Watch>> {
        match self {
            Self::Fixed(_) => None,
            Self::Rules(watch) => Some(watch),
        }
    }

    fn get(&self) -> Duration {
        match self {
            Self::Fixed(started) => *started,
            Self::Rules(watch) => watch.rules().started_after,
        }
    }
}

impl From<Duration> for StartedAfter {
    fn from(started: Duration) -> Self {
        Self::Fixed(started)
    }
}

/// The token an account uses on each server, by machine identifier.
type ServerTokens = HashMap<String, String>;

/// The watch sync of every linked user.
pub struct WatchSync {
    /// The Plex servers and libraries as they are at each run: live
    /// settings (P3-10, P3-11).
    catalog: Arc<LiveCatalog>,
    accounts: Arc<PlexAccounts>,
    started: StartedAfter,
    interval: Duration,
    users: Mutex<HashMap<LocalUserId, Arc<UserRuns>>>,
    /// The section an item only Spoolframe knows is in, by PMS address and
    /// key: an item never moves, and asking Plex at every run would be a
    /// call per item.
    sections: Mutex<HashMap<(String, MediaId), Option<String>>>,
    /// Each PMS's machine identifier, by address.
    machines: Mutex<HashMap<String, String>>,
    /// The token each linked account uses on each server, by machine
    /// identifier, as plex.tv's resources listed them.
    /// Kept with the link generation they were listed under
    /// ([`UserRuns::generation`]).
    access: Mutex<HashMap<LocalUserId, (u64, ServerTokens)>>,
    /// Each linked user's scheduled runs.
    tasks: Mutex<HashMap<LocalUserId, tokio::task::AbortHandle>>,
    /// Runs since the server started that synced, and that could not
    /// (P3-14). A dry run is not one.
    runs_ok: crate::meter::Counter,
    runs_failed: crate::meter::Counter,
    /// Where each run's time goes.
    histograms: std::sync::OnceLock<Arc<crate::meter::Histograms>>,
}

impl std::fmt::Debug for WatchSync {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WatchSync")
            .field("interval", &self.interval)
            .finish_non_exhaustive()
    }
}

fn clock(ms: u64) -> String {
    let s = ms / 1000;
    format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// Why a server was skipped, for people.
fn why(server: &str, e: &CatalogError) -> String {
    match e {
        CatalogError::Unreachable { .. } => format!("{server} can't be reached"),
        other => format!("{server} answered: {other}"),
    }
}

impl WatchSync {
    /// The sync of every user `accounts` links. `started` is the watch
    /// rules' threshold for "in progress", read at each run; `interval`
    /// how often each user is synced when nothing changes.
    pub fn new(
        catalog: Arc<LiveCatalog>,
        accounts: Arc<PlexAccounts>,
        started: impl Into<StartedAfter>,
        interval: Duration,
    ) -> Self {
        Self {
            catalog,
            accounts,
            started: started.into(),
            interval,
            users: Mutex::default(),
            sections: Mutex::default(),
            machines: Mutex::default(),
            access: Mutex::default(),
            tasks: Mutex::default(),
            runs_ok: Default::default(),
            runs_failed: Default::default(),
            histograms: std::sync::OnceLock::new(),
        }
    }

    /// Observe each run's time into `histograms` (P3-14).
    pub fn record_into(&self, histograms: Arc<crate::meter::Histograms>) {
        let _ = self.histograms.set(histograms);
    }

    /// Runs that synced, and runs that could not, since the server started
    /// (P3-14).
    pub fn run_counts(&self) -> (u64, u64) {
        (self.runs_ok.get(), self.runs_failed.get())
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }

    pub fn accounts(&self) -> &Arc<PlexAccounts> {
        &self.accounts
    }

    fn runs(&self, user: LocalUserId) -> Arc<UserRuns> {
        self.users.lock().entry(user).or_default().clone()
    }

    /// `user`'s last run since the server started, and whether one is
    /// going on.
    pub fn status(&self, user: LocalUserId) -> (Option<PlexSyncRun>, bool) {
        let runs = self.runs(user);
        let last = runs.last.lock().clone();
        (last, runs.running.try_lock().is_err())
    }

    /// One run of `user`'s: plan, and apply unless `dry_run`.
    pub async fn run(&self, user: LocalUserId, dry_run: bool) -> Result<Report, SyncError> {
        use tracing::Instrument as _;
        // Never the user: spans are exported (P3-14). The run's log lines
        // name them.
        let span = tracing::info_span!("plex sync run", dry_run);
        let began = std::time::Instant::now();
        let ran = self.run_once(user, dry_run).instrument(span).await;
        if !dry_run {
            let outcome = match &ran {
                Ok(_) => {
                    self.runs_ok.inc();
                    "ok"
                }
                Err(_) => {
                    self.runs_failed.inc();
                    "failed"
                }
            };
            if let Some(histograms) = self.histograms.get() {
                histograms.observe(
                    &crate::meter::histogram::PLEX_SYNC_DURATION,
                    began.elapsed().as_secs_f64(),
                    &[("outcome", outcome)],
                );
            }
        }
        ran
    }

    /// Each Plex server as `user`'s linked account sees it: its own
    /// token there, every section (PX-40's import reads their playlists),
    /// by the server's id here. A server the account has no access to is
    /// left out, with a note.
    pub async fn user_views(
        &self,
        user: LocalUserId,
    ) -> Result<(Vec<(String, PlexCatalog)>, Vec<String>), SyncError> {
        let generation = self.runs(user).generation();
        let link = self
            .accounts
            .link(user)
            .await?
            .ok_or(SyncError::NotLinked)?;
        let composite = self.catalog.composite().ok_or(CatalogError::NotSetUp)?;
        let (mut views, mut notes) = (Vec::new(), Vec::new());
        let mut refreshed = false;
        for server in composite.servers() {
            let plex = match &link {
                Link::Owner => server.catalog.unrestricted(),
                Link::Account(account) => {
                    match self
                        .token_on(user, generation, account, server, &mut refreshed)
                        .await
                    {
                        Ok(token) => server.catalog.with_token(Some(token)),
                        Err(reason) => {
                            notes.push(reason);
                            continue;
                        }
                    }
                }
            };
            views.push((server.id.clone(), plex));
        }
        Ok((views, notes))
    }

    async fn run_once(&self, user: LocalUserId, dry_run: bool) -> Result<Report, SyncError> {
        let runs = self.runs(user);
        let _running = runs.running.lock().await;
        // Before the link is read: a link made after it is a later one.
        let generation = runs.generation();
        let stored = self.accounts.store().plex_sync_link(user).await?;
        let link = self
            .accounts
            .link(user)
            .await?
            .ok_or(SyncError::NotLinked)?;
        let composite = self.catalog.composite().ok_or(CatalogError::NotSetUp)?;
        let principal = Principal::LocalUser(user);
        let read_at = self.accounts.store().now();
        let rows = self.accounts.store().all_watch(principal).await?;
        let saved_for = self.accounts.store().all_watch_ids(principal).await?;
        let mut report = Report::default();
        let mut refreshed = false;
        for server in composite.servers() {
            let on = self
                .on_server(
                    user,
                    generation,
                    &link,
                    server,
                    &composite,
                    &mut refreshed,
                    &mut report,
                )
                .await;
            if let Some(on) = on {
                let rows = Read {
                    rows: &rows,
                    ids: &saved_for,
                    at: read_at,
                    stored,
                    generation,
                };
                self.sync_server(principal, server, on, rows, dry_run, &mut report)
                    .await;
            }
        }
        if !dry_run && runs.generation() == generation {
            *runs.last.lock() = Some(report.run(self.accounts.store().now()));
        }
        Ok(report)
    }

    /// `user`'s account on `server` and the sections synced there; `None`,
    /// with a note when it matters, when nothing is synced there.
    #[allow(clippy::too_many_arguments)]
    async fn on_server(
        &self,
        user: LocalUserId,
        generation: u64,
        link: &Link,
        server: &PlexSource,
        composite: &Composite,
        refreshed: &mut bool,
        report: &mut Report,
    ) -> Option<OnServer> {
        // Which way is the person's own, on this server (P9-12); a source
        // only takes part or is left out.
        let way = match self
            .accounts
            .store()
            .plex_sync_direction(Principal::LocalUser(user), &server.id.as_str().into())
            .await
        {
            Ok(way) => way,
            Err(e) => {
                report.notes.push(format!("{} skipped: {e}", server.name));
                return None;
            }
        };
        if way == SyncDirection::Off {
            return None;
        }
        let (mut sections, mut libraries) = (HashMap::new(), Vec::new());
        match composite.synced(&server.id) {
            Synced::Sections(chosen) => {
                for (section, _, name) in chosen {
                    sections.insert(section, way);
                    libraries.push(name);
                }
            }
            Synced::Every(_) => match server.catalog.sections().await {
                Ok(all) => {
                    for s in all {
                        if matches!(s.kind, Some(LibraryKind::Movies | LibraryKind::Shows)) {
                            sections.insert(s.key, way);
                            libraries.push(s.title);
                        }
                    }
                }
                Err(e) => {
                    report.notes.push(format!(
                        "{}'s libraries skipped: {}",
                        server.name,
                        why(&server.name, &e)
                    ));
                    return None;
                }
            },
        }
        if sections.is_empty() {
            return None;
        }
        let plex = match link {
            Link::Owner => server.catalog.unrestricted(),
            Link::Account(account) => match self
                .token_on(user, generation, account, server, refreshed)
                .await
            {
                Ok(token) => server.catalog.with_token(Some(token)),
                Err(reason) => {
                    report
                        .notes
                        .push(format!("{} skipped: {reason}", libraries.join(", ")));
                    return None;
                }
            },
        };
        Some(OnServer {
            plex,
            sections,
            libraries,
        })
    }

    /// The token `account` uses on `server`: plex.tv's for that server, or
    /// the account's own when plex.tv cannot be asked (it works on the
    /// account's own servers). plex.tv is asked at most once a run, and
    /// only when the server is not known yet.
    async fn token_on(
        &self,
        user: LocalUserId,
        generation: u64,
        account: &AccountLink,
        server: &PlexSource,
        refreshed: &mut bool,
    ) -> Result<String, String> {
        let machine = self
            .machine(&server.catalog)
            .await
            .map_err(|e| why(&server.name, &e))?;
        let no_access = || format!("the linked Plex account has no access to {}", server.name);
        if let Some(token) = self.known_token(user, generation, &machine) {
            return Ok(token);
        }
        if *refreshed {
            return Err(no_access());
        }
        *refreshed = true;
        match self.accounts.servers(&account.token).await {
            Ok(resources) => {
                let tokens: HashMap<String, String> = resources
                    .into_iter()
                    .filter_map(|r| Some((r.machine_id, r.access_token?)))
                    .collect();
                // Kept only under the link they were listed for.
                if self.runs(user).generation() == generation {
                    self.access
                        .lock()
                        .insert(user, (generation, tokens.clone()));
                }
                tokens.get(&machine).cloned().ok_or_else(no_access)
            }
            Err(e) => {
                tracing::warn!(
                    user = %user,
                    error = %e,
                    "cannot list the linked Plex account's servers; trying its own token"
                );
                Ok(account.token.clone())
            }
        }
    }

    fn known_token(&self, user: LocalUserId, generation: u64, machine: &str) -> Option<String> {
        self.access
            .lock()
            .get(&user)
            .filter(|(listed_under, _)| *listed_under == generation)
            .and_then(|(_, tokens)| tokens.get(machine).cloned())
    }

    /// The machine identifier of the PMS `plex` reaches, asked once.
    async fn machine(&self, plex: &PlexCatalog) -> Result<String, CatalogError> {
        let url = plex.base_url().to_owned();
        let known = self.machines.lock().get(&url).cloned();
        if let Some(id) = known {
            return Ok(id);
        }
        // A PMS that names no machine is not remembered as "": every
        // token looked up under it would be none, and the run would say
        // the account has no access until a restart (review 2026-10-11
        // L35). The next run asks again.
        let Some(id) = plex.machine_id().await? else {
            return Err(CatalogError::Backend {
                url,
                call: "GET /identity".into(),
                item: None,
                message: "no machineIdentifier in the answer".into(),
            });
        };
        self.machines.lock().insert(url, id.clone());
        Ok(id)
    }

    /// Forget what `user`'s account was told about servers: plex.tv is
    /// asked again at their next run.
    fn forget_access(&self, user: LocalUserId) {
        self.access.lock().remove(&user);
    }

    /// The section each of `ids` is in, asked of Plex once per item, up to
    /// [`SECTION_LOOKUPS`] at once; left out for one Plex does not have.
    async fn sections_of(&self, plex: &PlexCatalog, ids: &[MediaId]) -> HashMap<MediaId, String> {
        let url = plex.base_url().to_owned();
        let mut found = HashMap::new();
        let mut missing = Vec::new();
        {
            let cache = self.sections.lock();
            for id in ids {
                match cache.get(&(url.clone(), id.clone())) {
                    Some(Some(section)) => {
                        found.insert(id.clone(), section.clone());
                    }
                    Some(None) => {}
                    None => missing.push(id.clone()),
                }
            }
        }
        let asked: Vec<_> = stream::iter(missing)
            .map(|id| async move {
                let section = plex.section_of(&id).await;
                (id, section)
            })
            .buffer_unordered(SECTION_LOOKUPS)
            .collect()
            .await;
        for (id, section) in asked {
            let asked = match section {
                Ok(section) => Some(section),
                // Gone from Plex: nothing to send it to.
                Err(CatalogError::NotFound(_)) => Some(None),
                // Asked again next run.
                Err(e) => {
                    tracing::debug!(item = %id, error = %e, "cannot tell which library an item is in");
                    None
                }
            };
            if let Some(section) = &asked {
                self.sections
                    .lock()
                    .insert((url.clone(), id.clone()), section.clone());
            }
            if let Some(Some(section)) = asked {
                found.insert(id, section);
            }
        }
        found
    }

    async fn sync_server(
        &self,
        principal: Principal,
        server: &PlexSource,
        on: OnServer,
        read: Read<'_>,
        dry_run: bool,
        report: &mut Report,
    ) {
        let rows = read.rows;
        // Only a local user links a Plex account (P7-06).
        let Principal::LocalUser(user) = principal else {
            return;
        };
        // The rules as they are now: they change at run time.
        let started = self.started.get();
        let store = self.accounts.store();
        let server_id = PlexServerId::from(server.id.as_str());
        let known = async {
            let kept = store
                .plex_sync_baseline(user, &server_id, read.stored.generation)
                .await?;
            let strangers = store.plex_sync_strangers(user, &server_id).await?;
            Ok::<_, StoreError>((kept, strangers))
        };
        let (kept, mut strangers) = match known.await {
            Ok(known) => known,
            Err(e) => {
                report
                    .notes
                    .push(format!("{} skipped: {e}", on.libraries.join(", ")));
                return;
            }
        };
        let keys: HashSet<String> = on.sections.keys().cloned().collect();
        let plex = match on.plex.watch_states(Some(&keys)).await {
            Ok(plex) => plex,
            Err(e) => {
                self.forget_access(user);
                report.notes.push(format!(
                    "{} skipped: {}",
                    on.libraries.join(", "),
                    why(&server.name, &e)
                ));
                return;
            }
        };
        report.libraries += u32::try_from(on.libraries.len()).unwrap_or(u32::MAX);
        // The rows as read, by their own IDs: a pull writes only over the
        // row it was planned from.
        let seen: HashMap<&MediaId, &WatchRow> =
            rows.iter().map(|row| (&row.media_id, row)).collect();
        // Both sides in the server's own IDs: the rows of its items only.
        let rows: Vec<WatchRow> = rows
            .iter()
            .filter_map(|row| {
                let (from, local) = ids::media_local(&row.media_id);
                (from == server.id).then(|| WatchRow {
                    media_id: local,
                    ..row.clone()
                })
            })
            .collect();
        let mut section: HashMap<MediaId, String> = plex
            .iter()
            .map(|w| (w.id.clone(), w.section.clone()))
            .collect();
        let here = only_here(&rows, &plex, started);
        section.extend(self.sections_of(&on.plex, &here).await);
        let direction = |id: &MediaId| {
            section
                .get(id)
                .and_then(|s| on.sections.get(s))
                .copied()
                .unwrap_or(SyncDirection::Off)
        };
        let runs = self.runs(user);
        // No baseline: the first run on this server under this link. It
        // takes nothing as cleared, as nothing was listed before. For a
        // user from before baselines were kept (the upgrade to 0.21.2),
        // what their account listed then is unknown: an old state here
        // Plex lacks may be one Plex was told to forget, so it is not sent
        // where Plex's state is taken too, at this run or later, until it
        // changes here; this run only records the baseline. A link made
        // since had nothing listed before it, and its history is sent.
        let before = kept.as_ref().map_or_else(
            || Listed {
                since: read.stored.unknown.then_some(read.at),
                ..Listed::default()
            },
            Listed::kept,
        );
        let planned = plan(&rows, &plex, &before, started, direction);
        report.skipped += planned.skipped;
        // What the next run takes as listed now: what Plex listed, the
        // clears not made (still to make, never to send back), and what
        // Plex was told it has.
        let mut listed_now: HashMap<String, ListedState> = plex
            .iter()
            .map(|w| {
                let state = ListedState {
                    watched: w.watched,
                    position_ms: w.position_ms.and_then(|p| i64::try_from(p).ok()),
                    plex_at: w.last_viewed_at,
                };
                (w.id.to_string(), state)
            })
            .collect();
        let mut made: HashSet<MediaId> = HashSet::new();
        let by_id: HashMap<&MediaId, &PlexWatch> = plex.iter().map(|w| (&w.id, w)).collect();
        let described = |action: &Action| described(&server.id, action, &by_id);
        // Clears first, each read by its key, so the guard counts only
        // what Plex confirmed: a held clear is made at a later run.
        let mut clears: HashMap<MediaId, Result<bool, String>> = HashMap::new();
        let mut confirmed = Vec::new();
        let mut candidates = 0;
        for action in &planned.actions {
            let Action::Clear { id } = action else {
                continue;
            };
            candidates += 1;
            let (line, _) = described(action);
            let listed = by_id.get(id).copied();
            match self
                .checked(
                    user,
                    &server.id,
                    &on.plex,
                    action,
                    listed,
                    &read,
                    &mut strangers,
                    &line,
                )
                .await
            {
                Ok(_) => confirmed.push(id.clone()),
                Err(failed) => {
                    clears.insert(id.clone(), Err(failed));
                }
            }
        }
        let unconfirmed = candidates - confirmed.len();
        let collapsed = listing_collapsed(candidates, unconfirmed) && !confirmed.is_empty();
        if collapsed {
            tracing::warn!(
                user = %user,
                server = %server.id,
                candidates,
                unconfirmed,
                "Plex watch sync: most items gone from Plex's listing are still watched or started there, or cannot be read; nothing is taken as unwatched this run"
            );
            report.notes.push(format!(
                "{}: {candidates} items gone from Plex's listing, {unconfirmed} of them not confirmed unwatched by Plex; none taken as unwatched",
                on.libraries.join(", ")
            ));
        } else if confirmed.len() > MAX_CLEARED {
            let later = confirmed.len() - MAX_CLEARED;
            tracing::info!(
                user = %user,
                server = %server.id,
                confirmed = confirmed.len(),
                later,
                "Plex watch sync: more items unwatched in Plex than one run takes; the rest at the next runs"
            );
            report.notes.push(format!(
                "{}: {later} more items unwatched in Plex are taken at the next runs",
                on.libraries.join(", ")
            ));
        }
        for (n, id) in confirmed.into_iter().enumerate() {
            clears.insert(id, Ok(!collapsed && n < MAX_CLEARED));
        }
        for action in &planned.actions {
            let (line, pulled) = described(action);
            if let Action::Clear { id } = action {
                match clears.remove(id) {
                    Some(Ok(true)) => {}
                    // Held: kept in the baseline, to be made later.
                    Some(Ok(false)) => {
                        report.skipped += 1;
                        continue;
                    }
                    Some(Err(failed)) => {
                        report.failed.push(failed);
                        continue;
                    }
                    // Every clear was checked above.
                    None => continue,
                }
            } else {
                let listed = by_id.get(action.id()).copied();
                match self
                    .checked(
                        user,
                        &server.id,
                        &on.plex,
                        action,
                        listed,
                        &read,
                        &mut strangers,
                        &line,
                    )
                    .await
                {
                    // A listing that left out an item Plex has watched:
                    // a scrobble would only add a play to its history.
                    Ok(Some(there))
                        if there.watched && matches!(action, Action::PushWatched { .. }) =>
                    {
                        report.skipped += 1;
                        continue;
                    }
                    Ok(_) => {}
                    Err(failed) => {
                        report.failed.push(failed);
                        continue;
                    }
                }
            }
            if !dry_run && runs.generation() != read.generation {
                report
                    .notes
                    .push("Stopped: the Plex link changed during the run".to_owned());
                break;
            }
            if !dry_run {
                match self
                    .apply(principal, &server.id, &on.plex, action, &by_id, &seen)
                    .await
                {
                    Ok(true) => {}
                    // Changed here since it was read: the next run plans
                    // it again, from both sides as they are then.
                    Ok(false) => {
                        report.skipped += 1;
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(user = %user, item = line, error = %e, "Plex watch sync");
                        report.failed.push(format!("{line} ({e})"));
                        continue;
                    }
                }
            }
            made.insert(action.id().clone());
            if pulled {
                report.pulled.push(line);
            } else {
                report.pushed.push(line);
            }
        }
        if dry_run {
            return;
        }
        for action in &planned.actions {
            let id = action.id().to_string();
            let told = match action {
                // As the baseline had it: only a listed item is cleared.
                Action::Clear { .. } if !made.contains(action.id()) => Some(
                    kept.as_ref()
                        .and_then(|k| k.items.get(&id))
                        .copied()
                        .unwrap_or(TOLD_WATCHED),
                ),
                Action::PushWatched { .. } if made.contains(action.id()) => Some(TOLD_WATCHED),
                Action::PushPosition { position_ms, .. } if made.contains(action.id()) => {
                    Some(ListedState {
                        watched: false,
                        position_ms: i64::try_from(*position_ms).ok(),
                        plex_at: None,
                    })
                }
                _ => None,
            };
            if let Some(state) = told {
                listed_now.insert(id, state);
            }
        }
        let baseline = PlexBaseline {
            read_at: read.at,
            held_before: before.since,
            items: listed_now,
        };
        // Kept only under the link the run began under, as it was read
        // then: a relink since dropped the baselines and refuses this
        // one, and so does a link made since (it may be another account
        // than the one this run listed).
        if let Err(e) = store
            .replace_plex_sync_baseline(user, &server_id, read.stored, &baseline)
            .await
        {
            tracing::warn!(user = %user, server = %server.id, error = %e, "cannot keep what Plex listed");
            report.notes.push(format!(
                "{}: what Plex listed could not be kept: {e}",
                on.libraries.join(", ")
            ));
        }
    }

    /// What `action`'s key holds in Plex, checked before the action:
    /// the item as Plex has it (`None` when there is nothing to compare,
    /// and it was not asked), or, when neither side is to be written,
    /// the report's line saying why. `listed` is the item as Plex listed
    /// it, if it did.
    ///
    /// After a Plex rebuild the key can be another item's: neither side
    /// is written. Looking at the item here moves its state to its new
    /// key (`Watch::relink`). A clear is read by its key too, whatever
    /// its ids: Plex must have it neither watched nor started, not merely
    /// left out of a listing. So is a watch sent for an item the listing
    /// left out: Plex may have it watched.
    #[allow(clippy::too_many_arguments)]
    async fn checked(
        &self,
        user: LocalUserId,
        server: &str,
        plex: &PlexCatalog,
        action: &Action,
        listed: Option<&PlexWatch>,
        read: &Read<'_>,
        strangers: &mut HashMap<MediaId, Vec<spoolframe_types::ExternalId>>,
        line: &str,
    ) -> Result<Option<PlexWatch>, String> {
        let store = self.accounts.store();
        let clearing = matches!(action, Action::Clear { .. });
        let unlisted_watch = listed.is_none() && matches!(action, Action::PushWatched { .. });
        let key = ids::media(server, action.id().clone());
        let saved_for = read.ids.get(&key).map_or(&[][..], Vec::as_slice);
        let local = action.id().clone();
        let strange = strangers.get(&local).cloned();
        let there = if listed.is_some()
            || clearing
            || unlisted_watch
            || !saved_for.is_empty()
            || strange.is_some()
        {
            match held_by_key(plex, action.id(), listed).await {
                Ok(there) => Some(there),
                Err(e) => {
                    tracing::warn!(user = %user, item = line, error = %e, "Plex watch sync");
                    return Err(format!("{line} ({e})"));
                }
            }
        } else {
            // Nothing to compare: not asked.
            None
        };
        let same = match &there {
            None => true,
            Some(None) => false,
            Some(Some(w)) => same_item(saved_for, strange.as_deref(), &w.external_ids),
        };
        if same && strange.is_some() {
            strangers.remove(&local);
            if let Err(e) = store
                .forget_plex_sync_stranger(user, &server.into(), &local)
                .await
            {
                tracing::warn!(user = %user, item = line, error = %e, "Plex watch sync: cannot forget a key found to be another item's");
            }
        }
        if !same {
            let mut was = strange.unwrap_or_default();
            was.extend(saved_for.iter().cloned());
            was.sort();
            was.dedup();
            // Kept over a restart: a run that finds the key with no ids
            // to tell by still knows it is another item's.
            if !was.is_empty() {
                if let Err(e) = store
                    .set_plex_sync_stranger(user, &server.into(), &local, &was)
                    .await
                {
                    tracing::warn!(user = %user, item = line, error = %e, "Plex watch sync: cannot keep a key found to be another item's");
                }
                strangers.insert(local, was);
            }
            tracing::info!(user = %user, item = line, "Plex watch sync: the key is another item's now");
            return Err(format!("{line} (its Plex key is another item's now)"));
        }
        let there = there.flatten();
        if clearing
            && there
                .as_ref()
                .is_none_or(|w| w.watched || w.position_ms.is_some())
        {
            tracing::warn!(
                user = %user,
                item = line,
                "Plex watch sync: left out of Plex's listing, but Plex still has it watched or started"
            );
            return Err(format!("{line} (Plex still has it watched or started)"));
        }
        Ok(there)
    }

    async fn apply(
        &self,
        principal: Principal,
        server: &str,
        plex: &PlexCatalog,
        action: &Action,
        theirs: &HashMap<&MediaId, &PlexWatch>,
        seen: &HashMap<&MediaId, &WatchRow>,
    ) -> Result<bool, SyncError> {
        match action {
            Action::Pull { id } => {
                let w = theirs[id];
                let media_id = ids::media(server, id.clone());
                let show = w.show.as_ref().map(|s| ids::media(server, s.clone()));
                let saved = self
                    .accounts
                    .store()
                    .save_watch_unless_changed(
                        principal,
                        WatchUpdate {
                            media_id: &media_id,
                            show_id: show.as_ref(),
                            external_ids: &w.external_ids,
                            show_ids: &[],
                            position_ms: w.position_ms.map(|p| p as i64),
                            duration_ms: w.duration_ms.map(|d| d as i64),
                            watched: w.watched,
                            // Hides are this server's own (P1-22).
                            unhide: false,
                        },
                        w.last_viewed_at.unwrap_or(0),
                        seen.get(&media_id).copied(),
                    )
                    .await?;
                // A finish from Plex may end a removed Next up run: the
                // person's kept Next up goes, and their devices are told,
                // with nothing to sync back.
                if saved && let Some(watch) = self.started.watch() {
                    watch.pulled(principal, &ids::media(server, id.clone()));
                }
                return Ok(saved);
            }
            Action::Clear { id } => {
                let media_id = ids::media(server, id.clone());
                let store = self.accounts.store();
                let saved = store
                    .save_watch_unless_changed(
                        principal,
                        WatchUpdate {
                            media_id: &media_id,
                            show_id: None,
                            external_ids: &[],
                            show_ids: &[],
                            position_ms: None,
                            duration_ms: None,
                            watched: false,
                            unhide: false,
                        },
                        // Plex says no time it was cleared: now.
                        store.now(),
                        seen.get(&media_id).copied(),
                    )
                    .await?;
                // An unwatch from Plex changes Next up as a finish does:
                // the kept walk goes and the devices are told, with
                // nothing to sync back.
                if saved && let Some(watch) = self.started.watch() {
                    watch.pulled(principal, &ids::media(server, id.clone()));
                }
                return Ok(saved);
            }
            Action::PushWatched { id } => plex.set_watched(id, true).await?,
            Action::PushUnwatched { id } => plex.set_watched(id, false).await?,
            Action::PushPosition { id, position_ms } => {
                plex.set_position(id, *position_ms).await?;
            }
        }
        Ok(true)
    }

    /// Run every linked user now, every interval and soon after their
    /// state changes (`schedule`), and follow links made and removed,
    /// for as long as the server runs.
    pub fn start(self: &Arc<Self>, changes: tokio::sync::broadcast::Receiver<WatchChange>) {
        let sync = self.clone();
        // Before anything else can link: none is missed.
        let mut links = self.accounts.changes();
        tokio::spawn(crate::catalog::scope::whole(WHOLE_CATALOG, async move {
            sync.reconcile(&changes).await;
            loop {
                let user = match links.recv().await {
                    Ok(user) => user,
                    // Links made or removed were missed: who is linked is
                    // read again, as at start (review 2026-10-11 L36).
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                        tracing::warn!(missed, "Plex link changes were missed; reading them again");
                        sync.reconcile(&changes).await;
                        continue;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                };
                match sync.accounts.link(user).await {
                    Ok(Some(_)) => sync.follow(user, changes.resubscribe()),
                    Ok(None) => sync.unfollow(user),
                    Err(e) => tracing::warn!(user = %user, error = %e, "cannot read a Plex link"),
                }
            }
        }));
    }

    /// Follow every user linked to Plex now and no one else: at start,
    /// and after link changes were missed.
    async fn reconcile(self: &Arc<Self>, changes: &tokio::sync::broadcast::Receiver<WatchChange>) {
        let users = match self.accounts.users().await {
            Ok(users) => users,
            Err(e) => {
                tracing::warn!(error = %e, "cannot list who is linked to Plex");
                return;
            }
        };
        let linked: HashSet<LocalUserId> = users
            .into_iter()
            .filter(|(_, link)| link.is_some())
            .map(|(user, _)| user.id)
            .collect();
        let followed: Vec<LocalUserId> = self.tasks.lock().keys().copied().collect();
        for user in &followed {
            if !linked.contains(user) {
                self.unfollow(*user);
            }
        }
        for user in linked {
            if !followed.contains(&user) {
                self.follow(user, changes.resubscribe());
            }
        }
    }

    /// Start (or start again) `user`'s scheduled runs.
    fn follow(
        self: &Arc<Self>,
        user: LocalUserId,
        changes: tokio::sync::broadcast::Receiver<WatchChange>,
    ) {
        self.forget_access(user);
        // A run still going under another link stops, and keeps nothing.
        self.runs(user).relinked();
        let sync = self.clone();
        let task = tokio::spawn(crate::catalog::scope::whole(WHOLE_CATALOG, async move {
            let principal = Principal::LocalUser(user);
            schedule(sync.interval, changes, principal, || sync.run_logged(user)).await;
        }));
        let before = self.tasks.lock().insert(user, task.abort_handle());
        if let Some(before) = before {
            before.abort();
        }
    }

    /// Stop `user`'s runs: unlinked, not synced.
    fn unfollow(&self, user: LocalUserId) {
        let task = self.tasks.lock().remove(&user);
        if let Some(task) = task {
            task.abort();
        }
        self.forget_access(user);
        self.runs(user).relinked();
        *self.runs(user).last.lock() = None;
    }

    async fn run_logged(&self, user: LocalUserId) {
        match self.run(user, false).await {
            Ok(r) => tracing::info!(
                user = %user,
                pulled = r.pulled.len(),
                pushed = r.pushed.len(),
                skipped = r.skipped,
                failed = r.failed.len(),
                notes = r.notes.join("; "),
                "Plex watch sync"
            ),
            Err(e) => {
                tracing::warn!(user = %user, error = %e, "Plex watch sync; trying again later");
                *self.runs(user).last.lock() = Some(PlexSyncRun {
                    at: self.accounts.store().now(),
                    notes: vec![format!("Not synced: {e}")],
                    ..PlexSyncRun::default()
                });
            }
        }
    }
}

/// When a user's sync runs: now, every `interval`, and shortly after a
/// change of `principal`'s state, until nothing can change any more. A
/// change brings the next run forward to [`SETTLE`] after it, but to no
/// sooner than [`CHANGE_INTERVAL`] after the run before.
async fn schedule<F, Fut>(
    interval: Duration,
    mut changes: tokio::sync::broadcast::Receiver<WatchChange>,
    principal: Principal,
    mut run: F,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = ()>,
{
    use tokio::sync::broadcast::error::TryRecvError;
    loop {
        // What changed before this run is in it.
        while !matches!(
            changes.try_recv(),
            Err(TryRecvError::Empty | TryRecvError::Closed)
        ) {}
        run().await;
        let ran = tokio::time::Instant::now();
        let timer = ran + interval;
        tokio::select! {
            () = tokio::time::sleep_until(timer) => {}
            changed = wait_for(&mut changes, principal) => {
                if !changed {
                    return;
                }
                let settled = tokio::time::Instant::now() + SETTLE;
                let soonest = settled.max(ran + CHANGE_INTERVAL);
                tokio::time::sleep_until(soonest.min(timer)).await;
            }
        }
    }
}

/// Wait for a change of `principal`'s state; `false` once nothing can
/// change any more. Falling behind counts as a change.
async fn wait_for(
    changes: &mut tokio::sync::broadcast::Receiver<WatchChange>,
    principal: Principal,
) -> bool {
    use tokio::sync::broadcast::error::RecvError;
    loop {
        match changes.recv().await {
            Ok(changed) if changed.written && changed.principal == principal => return true,
            Ok(_) => {}
            Err(RecvError::Lagged(_)) => return true,
            Err(RecvError::Closed) => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sync judges "in progress" by the rules as they are at its run,
    /// not as they were at start (review 2026-10-11 M27).
    #[tokio::test]
    async fn the_live_rules_threshold_is_read_at_each_run() {
        use crate::watch::{Watch, WatchRules};
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-sync-started").await;
        let store = crate::store::Store::open(dir.as_ref())
            .await
            .unwrap()
            .with_clock(crate::clock::Clock::frozen());
        let watch = Arc::new(Watch::new(
            store,
            Arc::new(LiveCatalog::default()),
            Arc::new(spoolframe_media::Prober::new(
                spoolframe_media::sandbox::Tool::unconfined("ffprobe"),
                spoolframe_media::Prober::DEFAULT_TIMEOUT,
            )),
            WatchRules::default(),
        ));
        let started = StartedAfter::Rules(watch.clone());
        let later = Duration::from_secs(600);
        assert_ne!(started.get(), later);
        watch.set_rules(WatchRules {
            started_after: later,
            ..WatchRules::default()
        });
        assert_eq!(started.get(), later);
    }

    const STARTED: Duration = Duration::from_secs(60);

    fn accounts_at(
        dir: &spoolframe_test_dir::TestDir,
        store: crate::store::Store,
    ) -> Arc<PlexAccounts> {
        Arc::new(PlexAccounts::new(
            crate::secrets::Secrets::new(dir.as_ref()),
            store,
            crate::plex_accounts::PlexSite {
                api: "http://127.0.0.1:9".parse().unwrap(),
                app: "http://127.0.0.1:9".parse().unwrap(),
            },
            None,
        ))
    }

    /// A PMS that names no machine is an error, not "" kept until a
    /// restart: once it names one, it is found (review 2026-10-11 L35).
    #[tokio::test]
    async fn a_pms_that_names_no_machine_is_asked_again() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-sync-machine").await;
        let store = crate::store::Store::open(dir.as_ref())
            .await
            .unwrap()
            .with_clock(crate::clock::Clock::frozen());
        let sync = WatchSync::new(Arc::default(), accounts_at(&dir, store), STARTED, STARTED);
        let pms = MockServer::start().await;
        let plex = PlexCatalog::new(pms.uri().parse().unwrap(), None).unwrap();
        Mock::given(method("GET"))
            .and(path("/identity"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "MediaContainer": {} })),
            )
            .up_to_n_times(1)
            .mount(&pms)
            .await;
        Mock::given(method("GET"))
            .and(path("/identity"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({ "MediaContainer": { "machineIdentifier": "tower" } }),
            ))
            .mount(&pms)
            .await;
        assert!(sync.machine(&plex).await.is_err());
        assert_eq!(sync.machine(&plex).await.unwrap(), "tower");
    }

    /// After missed link changes, a user followed but no longer linked
    /// is let go (review 2026-10-11 L36).
    #[tokio::test]
    async fn a_reconcile_lets_go_of_who_is_no_longer_linked() {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-sync-reconcile").await;
        let store = crate::store::Store::open(dir.as_ref())
            .await
            .unwrap()
            .with_clock(crate::clock::Clock::frozen());
        let alice = store
            .add_user("alice", None, "phc", spoolframe_types::Role::Consumer)
            .await
            .unwrap();
        let sync = Arc::new(WatchSync::new(
            Arc::default(),
            accounts_at(&dir, store),
            STARTED,
            STARTED,
        ));
        let (_tx, changes) = tokio::sync::broadcast::channel(4);
        sync.follow(alice, changes.resubscribe());
        assert!(sync.tasks.lock().contains_key(&alice));
        sync.reconcile(&changes).await;
        assert!(!sync.tasks.lock().contains_key(&alice));
    }

    /// The metrics count runs (P3-14): one that cannot sync is a failure,
    /// and a dry run is no run.
    #[tokio::test]
    async fn runs_are_counted_and_dry_runs_are_not() {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-sync-runs").await;
        let store = crate::store::Store::open(dir.as_ref())
            .await
            .unwrap()
            .with_clock(crate::clock::Clock::frozen());
        let alice = store
            .add_user("alice", None, "phc", spoolframe_types::Role::Consumer)
            .await
            .unwrap();
        let accounts = Arc::new(PlexAccounts::new(
            crate::secrets::Secrets::new(dir.as_ref()),
            store,
            crate::plex_accounts::PlexSite {
                api: "http://127.0.0.1:9".parse().unwrap(),
                app: "http://127.0.0.1:9".parse().unwrap(),
            },
            None,
        ));
        let sync = WatchSync::new(Arc::default(), accounts, STARTED, STARTED);
        assert!(matches!(
            sync.run(alice, true).await,
            Err(SyncError::NotLinked)
        ));
        assert_eq!(sync.run_counts(), (0, 0));
        assert!(sync.run(alice, false).await.is_err());
        assert_eq!(sync.run_counts(), (0, 1));
    }

    /// Each run is timed by its outcome; a dry run is not.
    #[tokio::test]
    async fn runs_are_timed_and_dry_runs_are_not() {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-sync-timed").await;
        let store = crate::store::Store::open(dir.as_ref())
            .await
            .unwrap()
            .with_clock(crate::clock::Clock::frozen());
        let alice = store
            .add_user("alice", None, "phc", spoolframe_types::Role::Consumer)
            .await
            .unwrap();
        let sync = WatchSync::new(Arc::default(), accounts_at(&dir, store), STARTED, STARTED);
        let histograms = Arc::new(crate::meter::Histograms::default());
        sync.record_into(histograms.clone());
        let _ = sync.run(alice, true).await;
        let _ = sync.run(alice, false).await;
        let family = histograms.family(&crate::meter::histogram::PLEX_SYNC_DURATION);
        let counts: Vec<_> = family
            .samples
            .iter()
            .map(|s| match &s.value {
                crate::meter::Value::Histogram(h) => (s.labels.clone(), h.count),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(counts, [(vec![("outcome", "failed".to_owned())], 1)]);
    }

    /// A run's span says whether it was a dry run, never whose it was:
    /// spans are exported, and no span names a user (P3-14).
    #[tokio::test]
    async fn a_run_s_span_does_not_name_its_user() {
        use tracing_subscriber::layer::SubscriberExt as _;

        /// Each span opened: its name and its fields' names.
        type Opened = Vec<(&'static str, Vec<&'static str>)>;

        #[derive(Clone, Default)]
        struct Fields(Arc<Mutex<Opened>>);

        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Fields {
            fn on_new_span(
                &self,
                attrs: &tracing::span::Attributes<'_>,
                _: &tracing::span::Id,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                let names = attrs.fields().iter().map(|f| f.name()).collect();
                self.0.lock().push((attrs.metadata().name(), names));
            }
        }

        let dir = spoolframe_test_dir::TestDir::new("spoolframe-sync-span").await;
        let store = crate::store::Store::open(dir.as_ref())
            .await
            .unwrap()
            .with_clock(crate::clock::Clock::frozen());
        let alice = store
            .add_user("alice", None, "phc", spoolframe_types::Role::Consumer)
            .await
            .unwrap();
        let sync = WatchSync::new(Arc::default(), accounts_at(&dir, store), STARTED, STARTED);
        let fields = Fields::default();
        let subscriber = tracing_subscriber::registry().with(fields.clone());
        let _guard = tracing::subscriber::set_default(subscriber);
        let _ = sync.run(alice, false).await;
        let spans = fields.0.lock().clone();
        assert!(
            spans
                .iter()
                .any(|(name, fields)| *name == "plex sync run" && fields == &["dry_run"]),
            "{spans:?}"
        );
    }

    /// A pull planned on the rows read before Plex answered does not
    /// overwrite a state saved here while it waited: the next run plans
    /// again from both.
    #[tokio::test]
    async fn a_pull_does_not_overwrite_a_state_saved_since_the_plan() {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-sync-pull-race").await;
        let store = crate::store::Store::open(dir.as_ref())
            .await
            .unwrap()
            .with_clock(crate::clock::Clock::frozen());
        let alice = store
            .add_user("alice", None, "phc", spoolframe_types::Role::Consumer)
            .await
            .unwrap();
        let principal = Principal::LocalUser(alice);
        let sync = WatchSync::new(
            Arc::default(),
            accounts_at(&dir, store.clone()),
            STARTED,
            STARTED,
        );
        let film = id(MediaKind::Movie, "7");
        let media_id = ids::media("plex", film.clone());
        let save = |position_ms: i64, at: i64| {
            let (store, media_id) = (store.clone(), media_id.clone());
            async move {
                let update = WatchUpdate {
                    media_id: &media_id,
                    show_id: None,
                    external_ids: &[],
                    show_ids: &[],
                    position_ms: Some(position_ms),
                    duration_ms: Some(3_600_000),
                    watched: false,
                    unhide: false,
                };
                store.save_watch_at(principal, update, at).await.unwrap();
            }
        };
        // What the run read, older than Plex's: a pull is planned.
        save(600_000, 100).await;
        let planned = store.all_watch(principal).await.unwrap();
        let seen = HashMap::from([(&media_id, &planned[0])]);
        // The player saves while the run waits on Plex.
        save(1_800_000, 300).await;
        let there = plex(&film, false, Some(900_000), 200);
        let theirs = HashMap::from([(&film, &there)]);
        let pms = PlexCatalog::new("http://127.0.0.1:9".parse().unwrap(), None).unwrap();
        let _ = sync
            .apply(
                principal,
                "plex",
                &pms,
                &Action::Pull { id: film.clone() },
                &theirs,
                &seen,
            )
            .await;
        let rows = store.all_watch(principal).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].position_ms, rows[0].updated_at),
            (Some(1_800_000), 300)
        );
    }

    /// A clear taken from Plex leaves the item unwatched with no position,
    /// and is a state the next plan leaves alone.
    #[tokio::test]
    async fn a_clear_taken_from_plex_is_unwatched_with_no_position() {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-sync-clear").await;
        let store = crate::store::Store::open(dir.as_ref())
            .await
            .unwrap()
            .with_clock(crate::clock::Clock::frozen());
        let alice = store
            .add_user("alice", None, "phc", spoolframe_types::Role::Consumer)
            .await
            .unwrap();
        let principal = Principal::LocalUser(alice);
        let sync = WatchSync::new(
            Arc::default(),
            accounts_at(&dir, store.clone()),
            STARTED,
            STARTED,
        );
        let film = id(MediaKind::Movie, "7");
        let media_id = ids::media("plex", film.clone());
        let update = WatchUpdate {
            media_id: &media_id,
            show_id: None,
            external_ids: &[],
            show_ids: &[],
            position_ms: Some(3_300_000),
            duration_ms: Some(3_600_000),
            watched: true,
            unhide: false,
        };
        store.save_watch_at(principal, update, 50).await.unwrap();
        let planned = store.all_watch(principal).await.unwrap();
        let seen = HashMap::from([(&media_id, &planned[0])]);
        let pms = PlexCatalog::new("http://127.0.0.1:9".parse().unwrap(), None).unwrap();
        let cleared = Action::Clear { id: film.clone() };
        let written = sync
            .apply(principal, "plex", &pms, &cleared, &HashMap::new(), &seen)
            .await
            .unwrap();
        assert!(written);
        let rows = store.all_watch(principal).await.unwrap();
        assert_eq!(
            (rows[0].watched, rows[0].position_ms, rows[0].duration_ms),
            (false, None, Some(3_600_000))
        );
        let local = [WatchRow {
            media_id: film.clone(),
            ..rows[0].clone()
        }];
        assert!(both(&local, &[], STARTED).is_empty());
    }

    /// A state saved with a legacy agent's id is the same item's as Plex's
    /// current agents list it: the ids are compared in one form.
    #[test]
    fn a_legacy_agent_s_id_is_the_same_item_as_its_current_form() {
        let there = [
            spoolframe_types::ExternalId::from("plex://movie/5d776c85fb0d55001f589f07"),
            spoolframe_types::ExternalId::from("imdb://tt0111161"),
        ];
        let saved = ["com.plexapp.agents.imdb://tt0111161?lang=en".into()];
        assert!(same_item(&saved, None, &there));
    }

    /// A legacy episode id that names its show with the episode as a
    /// fragment is that episode: another episode of the show under its
    /// key is another item.
    #[test]
    fn two_episodes_of_one_show_are_not_the_same_item() {
        let saved = ["com.plexapp.agents.thetvdb://121361?lang=en#s1e2".into()];
        let other = ["com.plexapp.agents.thetvdb://121361?lang=en#s1e3".into()];
        assert!(!same_item(&saved, None, &other));
        assert!(same_item(&saved, None, &["tvdb://121361#s1e2".into()]));
    }

    fn id(kind: MediaKind, key: &str) -> MediaId {
        MediaId::new(Namespace::Plex, kind, key).unwrap()
    }

    fn episode(key: &str) -> MediaId {
        id(MediaKind::Episode, key)
    }

    fn row(media: &MediaId, watched: bool, position_ms: Option<i64>, at: i64) -> WatchRow {
        WatchRow {
            media_id: media.clone(),
            show_id: None,
            position_ms,
            duration_ms: Some(3_600_000),
            watched,
            updated_at: at,
        }
    }

    fn plex(media: &MediaId, watched: bool, position_ms: Option<u64>, at: i64) -> PlexWatch {
        PlexWatch {
            id: media.clone(),
            show: None,
            watched,
            position_ms,
            duration_ms: Some(3_600_000),
            last_viewed_at: Some(at),
            external_ids: Vec::new(),
            title: media.to_string(),
            section: "1".into(),
        }
    }

    /// PX-04's plan: both ways, for everything.
    fn both(rows: &[WatchRow], plex: &[PlexWatch], started: Duration) -> Vec<Action> {
        plan(rows, plex, &Listed::default(), started, |_| {
            SyncDirection::Both
        })
        .actions
    }

    #[test]
    fn the_same_state_on_both_sides_does_nothing() {
        let e = episode("1");
        let m = id(MediaKind::Movie, "2");
        let planned = plan(
            &[row(&e, true, None, 10), row(&m, false, Some(600_000), 10)],
            &[plex(&e, true, None, 50), plex(&m, false, Some(610_000), 50)],
            &Listed::default(),
            STARTED,
            |_| SyncDirection::Both,
        );
        assert!(planned.actions.is_empty());
        assert_eq!(planned.skipped, 2);
    }

    #[test]
    fn what_only_plex_knows_is_pulled() {
        let banshee = episode("229060");
        assert_eq!(
            both(&[], &[plex(&banshee, true, None, 100)], STARTED),
            [Action::Pull { id: banshee }]
        );
    }

    #[test]
    fn a_newer_plex_state_is_pulled_and_a_newer_spoolframe_one_pushed() {
        let e = episode("1");
        assert_eq!(
            both(
                &[row(&e, false, Some(600_000), 10)],
                &[plex(&e, true, None, 20)],
                STARTED
            ),
            [Action::Pull { id: e.clone() }]
        );
        assert_eq!(
            both(
                &[row(&e, true, None, 30)],
                &[plex(&e, false, Some(600_000), 20)],
                STARTED
            ),
            [Action::PushWatched { id: e.clone() }]
        );
    }

    #[test]
    fn what_only_spoolframe_knows_is_pushed() {
        let e = episode("1");
        let m = id(MediaKind::Movie, "2");
        assert_eq!(
            both(
                &[row(&e, true, None, 10), row(&m, false, Some(120_000), 10)],
                &[],
                STARTED
            ),
            [
                Action::PushWatched { id: e },
                Action::PushPosition {
                    id: m,
                    position_ms: 120_000
                },
            ]
        );
    }

    #[test]
    fn a_few_seconds_of_trying_a_file_is_never_pushed() {
        let e = episode("228796");
        assert!(both(&[row(&e, false, Some(2_822), 100)], &[], STARTED).is_empty());
        // Nor does it hide what Plex has.
        assert_eq!(
            both(
                &[row(&e, false, Some(2_822), 100)],
                &[plex(&e, false, Some(900_000), 50)],
                STARTED
            ),
            [Action::Pull { id: e }]
        );
    }

    #[test]
    fn marked_unwatched_here_after_plex_s_last_view_is_pushed() {
        let e = episode("1");
        assert_eq!(
            both(
                &[row(&e, false, None, 30)],
                &[plex(&e, true, None, 20)],
                STARTED
            ),
            [Action::PushUnwatched { id: e.clone() }]
        );
        // Unwatched here with nothing in Plex: nothing to say.
        assert!(both(&[row(&e, false, None, 30)], &[], STARTED).is_empty());
    }

    #[test]
    fn a_pull_keeps_plex_s_time_so_the_next_plan_is_empty() {
        let e = episode("1");
        let there = plex(&e, false, Some(1_932_000), 1_790_906_395);
        assert_eq!(
            both(
                &[row(&e, true, None, 10)],
                std::slice::from_ref(&there),
                STARTED
            ),
            [Action::Pull { id: e.clone() }]
        );
        // What the pull writes: Plex's state, as of Plex's time.
        let pulled = row(&e, false, Some(1_932_000), 1_790_906_395);
        assert!(both(&[pulled], &[there], STARTED).is_empty());
    }

    #[test]
    fn a_rewatch_in_progress_is_the_same_on_both_sides() {
        let e = episode("1");
        // Plex: watched before, now 20 minutes in; Spoolframe: the same
        // position, not marked watched.
        assert!(
            both(
                &[row(&e, false, Some(1_200_000), 10)],
                &[plex(&e, true, Some(1_210_000), 50)],
                STARTED
            )
            .is_empty()
        );
    }

    /// A play finished here keeps the position it finished at, with
    /// watched: Plex is told it was watched, not where it stopped.
    #[test]
    fn a_play_finished_here_is_sent_as_watched() {
        let e = episode("1");
        assert_eq!(
            both(&[row(&e, true, Some(3_300_000), 30)], &[], STARTED),
            [Action::PushWatched { id: e.clone() }]
        );
        assert_eq!(
            both(
                &[row(&e, true, Some(3_300_000), 30)],
                &[plex(&e, false, Some(1_200_000), 20)],
                STARTED
            ),
            [Action::PushWatched { id: e }]
        );
    }

    /// Plex holds a play finished here only as the position it finished
    /// at (sent as progress before), as of no later than the finish: it
    /// is told it was watched.
    #[test]
    fn a_finish_plex_has_only_as_a_position_is_sent_as_watched() {
        let e = episode("1");
        assert_eq!(
            both(
                &[row(&e, true, Some(3_300_000), 30)],
                &[plex(&e, false, Some(3_300_000), 30)],
                STARTED
            ),
            [Action::PushWatched { id: e }]
        );
    }

    /// 0.21.1 sent a finish here to Plex as progress, which Plex keeps as
    /// a position with its `lastViewedAt` at the push: later than the
    /// finish. That is the finish, not a newer resume in Plex: it is never
    /// pulled back as unwatched and in progress. Plex is told it was
    /// watched where Spoolframe's state is sent, and From Plex leaves it.
    #[test]
    fn a_finish_plex_holds_as_a_later_position_is_never_pulled_back() {
        let e = episode("1");
        let rows = [row(&e, true, Some(3_300_000), 100)];
        let there = [plex(&e, false, Some(3_310_000), 200)];
        let way = |way: SyncDirection| plan(&rows, &there, &Listed::default(), STARTED, |_| way);
        assert_eq!(
            both(&rows, &there, STARTED),
            [Action::PushWatched { id: e.clone() }]
        );
        assert_eq!(
            way(SyncDirection::ToPlex).actions,
            [Action::PushWatched { id: e.clone() }]
        );
        assert!(way(SyncDirection::FromPlex).actions.is_empty());
    }

    /// Finished here, past the threshold with a position kept, and Plex
    /// has it watched with no offset (what a scrobble leaves): nothing
    /// is sent, or each run would add a play to Plex's history.
    #[test]
    fn a_finish_plex_has_as_watched_is_not_sent_again() {
        let e = episode("1");
        let rows = [row(&e, true, Some(3_300_000), 200)];
        let there = [plex(&e, true, None, 100)];
        assert!(both(&rows, &there, STARTED).is_empty());
        assert!(
            plan(&rows, &there, &Listed::default(), STARTED, |_| {
                SyncDirection::ToPlex
            })
            .actions
            .is_empty()
        );
    }

    /// Watched here and in Plex, then marked unwatched in Plex: it is no
    /// longer listed there, and the next run takes that, rather than
    /// sending the old state back.
    #[test]
    fn marked_unwatched_in_plex_is_taken_not_sent_back() {
        let e = episode("1");
        let m = id(MediaKind::Movie, "2");
        let before = Listed {
            at: 100,
            ids: HashSet::from([e.clone(), m.clone()]),
            since: None,
            told: HashSet::new(),
        };
        let rows = [row(&e, true, None, 50), row(&m, false, Some(600_000), 50)];
        assert_eq!(
            plan(&rows, &[], &before, STARTED, |_| SyncDirection::Both).actions,
            [
                Action::Clear { id: e.clone() },
                Action::Clear { id: m.clone() }
            ]
        );
        assert_eq!(
            plan(&rows, &[], &before, STARTED, |_| SyncDirection::FromPlex).actions,
            [
                Action::Clear { id: e.clone() },
                Action::Clear { id: m.clone() }
            ]
        );
        // To Plex: Spoolframe's state is sent, as before.
        assert_eq!(
            plan(&rows[..1], &[], &before, STARTED, |_| SyncDirection::ToPlex).actions,
            [Action::PushWatched { id: e.clone() }]
        );
        // Changed here since that run: the newer state is sent.
        assert_eq!(
            both(&[row(&e, true, None, 150)], &[], STARTED),
            plan(&[row(&e, true, None, 150)], &[], &before, STARTED, |_| {
                SyncDirection::Both
            })
            .actions
        );
        // Never listed: Spoolframe's alone, sent.
        assert_eq!(
            plan(
                &rows[..1],
                &[],
                &Listed {
                    at: 100,
                    ids: HashSet::new(),
                    since: None,
                    told: HashSet::new(),
                },
                STARTED,
                |_| { SyncDirection::Both }
            )
            .actions,
            [Action::PushWatched { id: e }]
        );
    }

    /// A push Plex acknowledged is kept in the baseline with no time of
    /// Plex's. Plex may not have kept it: until a listing has shown it,
    /// its absence is no unwatch there, and it is never cleared here. It
    /// is sent again where Spoolframe's state is sent.
    #[test]
    fn a_push_no_listing_has_shown_is_never_cleared() {
        let (told, listed) = (episode("1"), episode("2"));
        let baseline = PlexBaseline {
            read_at: 100,
            held_before: None,
            items: HashMap::from([
                (told.to_string(), TOLD_WATCHED),
                (
                    listed.to_string(),
                    ListedState {
                        plex_at: Some(90),
                        ..TOLD_WATCHED
                    },
                ),
            ]),
        };
        let before = Listed::kept(&baseline);
        let rows = [row(&told, true, None, 50), row(&listed, true, None, 50)];
        let way = |way: SyncDirection| plan(&rows, &[], &before, STARTED, |_| way).actions;
        assert_eq!(
            way(SyncDirection::Both),
            [
                Action::PushWatched { id: told.clone() },
                Action::Clear { id: listed.clone() }
            ]
        );
        assert_eq!(
            way(SyncDirection::FromPlex),
            [Action::Clear { id: listed.clone() }]
        );
    }

    /// Where what the account listed before is unknown (a user from
    /// before baselines were kept), a state here from before the first
    /// run that Plex lacks is not sent where Plex's state is taken too (it
    /// may have been marked unwatched there). One newer is; To Plex sends
    /// Spoolframe's state whatever Plex did.
    #[test]
    fn old_state_plex_lacks_is_not_sent_when_what_was_listed_is_unknown() {
        let (old, new) = (episode("1"), episode("2"));
        let rows = [row(&old, true, None, 50), row(&new, true, None, 150)];
        let unknown = Listed {
            since: Some(100),
            ..Listed::default()
        };
        assert_eq!(
            plan(&rows, &[], &unknown, STARTED, |_| SyncDirection::Both).actions,
            [Action::PushWatched { id: new.clone() }]
        );
        assert_eq!(
            plan(&rows, &[], &unknown, STARTED, |_| SyncDirection::ToPlex).actions,
            [
                Action::PushWatched { id: old },
                Action::PushWatched { id: new }
            ]
        );
    }

    /// Four items, each needing one thing: a pull of what only Plex has
    /// (1), a pull of a newer Plex state (2), a push of what only
    /// Spoolframe has (3), and a push of a newer Spoolframe state (4).
    fn four() -> (Vec<WatchRow>, Vec<PlexWatch>) {
        let (a, b, c, d) = (episode("1"), episode("2"), episode("3"), episode("4"));
        (
            vec![
                row(&b, false, Some(600_000), 10),
                row(&c, true, None, 10),
                row(&d, true, None, 30),
            ],
            vec![
                plex(&a, true, None, 10),
                plex(&b, true, None, 20),
                plex(&d, false, Some(600_000), 20),
            ],
        )
    }

    #[test]
    fn from_plex_only_pulls_and_never_writes_to_plex() {
        let (rows, theirs) = four();
        let planned = plan(&rows, &theirs, &Listed::default(), STARTED, |_| {
            SyncDirection::FromPlex
        });
        assert_eq!(
            planned.actions,
            [
                Action::Pull { id: episode("1") },
                Action::Pull { id: episode("2") }
            ]
        );
        assert_eq!(planned.skipped, 2);
    }

    #[test]
    fn to_plex_only_pushes_and_never_writes_to_spoolframe() {
        let (rows, theirs) = four();
        let planned = plan(&rows, &theirs, &Listed::default(), STARTED, |_| {
            SyncDirection::ToPlex
        });
        assert_eq!(
            planned.actions,
            [
                Action::PushWatched { id: episode("3") },
                Action::PushWatched { id: episode("4") }
            ]
        );
        assert_eq!(planned.skipped, 2);
    }

    #[test]
    fn off_does_neither_and_is_not_counted() {
        let (rows, theirs) = four();
        assert_eq!(
            plan(&rows, &theirs, &Listed::default(), STARTED, |_| {
                SyncDirection::Off
            }),
            Plan::default()
        );
    }

    #[test]
    fn both_does_all_four_and_each_library_goes_its_own_way() {
        let (rows, theirs) = four();
        assert_eq!(both(&rows, &theirs, STARTED).len(), 4);
        // Episodes 1 and 3 in a library synced from Plex, 2 and 4 in one
        // synced to it.
        let mixed = plan(&rows, &theirs, &Listed::default(), STARTED, |id| {
            match id.key() {
                "1" | "3" => SyncDirection::FromPlex,
                _ => SyncDirection::ToPlex,
            }
        });
        assert_eq!(
            mixed.actions,
            [
                Action::Pull { id: episode("1") },
                Action::PushWatched { id: episode("4") }
            ]
        );
    }

    /// P8-03: progress on a paired server's film, in progress or watched,
    /// is never sent to Plex, nor looked up there.
    #[test]
    fn a_paired_server_s_progress_never_goes_to_plex() {
        let fed = MediaId::federated(
            &"aaaaaaaaaaaaaaaa".parse().unwrap(),
            &id(MediaKind::Movie, "1"),
        );
        let rows = [
            row(&fed, false, Some(2_400_000), 10),
            row(
                &MediaId::federated(&"aaaaaaaaaaaaaaaa".parse().unwrap(), &episode("2")),
                true,
                None,
                10,
            ),
        ];
        assert!(both(&rows, &[], STARTED).is_empty());
        assert!(only_here(&rows, &[], STARTED).is_empty());
    }

    #[test]
    fn only_rows_with_something_to_send_that_plex_does_not_list_are_looked_up() {
        let (mut rows, theirs) = four();
        // A few seconds of trying a file: nothing to send, nothing to ask.
        rows.push(row(&episode("5"), false, Some(2_000), 10));
        assert_eq!(only_here(&rows, &theirs, STARTED), [episode("3")]);
    }

    #[test]
    fn only_plex_movies_and_episodes_take_part() {
        let track = id(MediaKind::Track, "5");
        assert!(both(&[row(&track, true, None, 10)], &[], STARTED).is_empty());
    }

    const ME: Principal = Principal::LocalUser(crate::store::users::LocalUserId::from_uuid(
        uuid::Uuid::from_u128(1),
    ));
    const SOMEONE_ELSE: Principal = Principal::LocalUser(
        crate::store::users::LocalUserId::from_uuid(uuid::Uuid::from_u128(2)),
    );

    /// A state of `principal`'s written.
    fn written(principal: Principal) -> WatchChange {
        WatchChange {
            principal,
            items: Vec::new(),
            written: true,
            shown: true,
            from: None,
        }
    }

    /// Run [`schedule`] every 2 minutes; the seconds at which it ran.
    fn scheduled() -> (
        tokio::sync::broadcast::Sender<WatchChange>,
        Arc<parking_lot::Mutex<Vec<u64>>>,
    ) {
        let changed = tokio::sync::broadcast::Sender::new(16);
        let changes = changed.subscribe();
        let runs = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let ran = runs.clone();
        let start = tokio::time::Instant::now();
        tokio::spawn(schedule(Duration::from_secs(120), changes, ME, move || {
            ran.lock().push(start.elapsed().as_secs());
            async {}
        }));
        (changed, runs)
    }

    /// A film playing: progress is written every 10 s. Each run reads all
    /// of Plex's watch state, so it is not one run per write.
    #[tokio::test(start_paused = true)]
    async fn changes_all_through_a_playback_run_the_sync_once_a_minute() {
        let (changed, runs) = scheduled();
        tokio::time::sleep(Duration::from_secs(3)).await;
        for _ in 0..30 {
            changed.send(written(ME)).unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
        assert_eq!(*runs.lock(), [0, 60, 120, 180, 240, 300]);
    }

    /// The minute is counted from the last run, not from the change, and
    /// the change still gets its 5 seconds to settle.
    #[tokio::test(start_paused = true)]
    async fn a_change_a_while_after_the_last_run_is_synced_within_seconds() {
        let (changed, runs) = scheduled();
        tokio::time::sleep(Duration::from_secs(70)).await;
        changed.send(written(ME)).unwrap();
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(*runs.lock(), [0, 75]);
    }

    /// The interval's run is due at 120 s. A change 3 s before it does not
    /// put it off to settle, and the intervals go on from that run.
    #[tokio::test(start_paused = true)]
    async fn a_change_just_before_the_interval_s_run_does_not_put_it_off() {
        let (changed, runs) = scheduled();
        tokio::time::sleep(Duration::from_secs(117)).await;
        changed.send(written(ME)).unwrap();
        tokio::time::sleep(Duration::from_secs(133)).await;
        assert_eq!(*runs.lock(), [0, 120, 240]);
    }

    /// Changes while a run waits to settle are in that run: none brings
    /// another one a minute later.
    #[tokio::test(start_paused = true)]
    async fn changes_before_a_run_are_in_it() {
        let (changed, runs) = scheduled();
        tokio::time::sleep(Duration::from_secs(70)).await;
        for _ in 0..3 {
            changed.send(written(ME)).unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        tokio::time::sleep(Duration::from_secs(80)).await;
        assert_eq!(*runs.lock(), [0, 75]);
    }

    /// Another user's changes are theirs: they bring no run of mine
    /// forward, and one of mine among them is not lost.
    #[tokio::test(start_paused = true)]
    async fn another_user_s_changes_do_not_run_mine_nor_hide_mine() {
        let (changed, runs) = scheduled();
        tokio::time::sleep(Duration::from_secs(70)).await;
        changed.send(written(SOMEONE_ELSE)).unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        changed.send(written(ME)).unwrap();
        changed.send(written(SOMEONE_ELSE)).unwrap();
        tokio::time::sleep(Duration::from_secs(9)).await;
        assert_eq!(*runs.lock(), [0, 76]);
        changed.send(written(SOMEONE_ELSE)).unwrap();
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(*runs.lock(), [0, 76]);
    }
}
