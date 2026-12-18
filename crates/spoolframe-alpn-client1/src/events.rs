//! Each connection's events stream (ARCHITECTURE §33): the server opens
//! it after `Hello` and writes `Event` frames on it for the life of the
//! connection.
//!
//! Writers take turns on one stream, so two frames never interleave, and
//! each stream has its own turn: a device that reads nothing holds up only
//! its own events.
//!
//! The server's addresses (PX-12) are pushed to a connection when it is
//! signed in, and to every signed-in connection when the endpoint's
//! addresses change. Each push reads the addresses while it holds the
//! stream's turn, so of two pushes on one stream the later one reads later:
//! the last frame a device gets is never older than the one before it.

use parking_lot::Mutex;
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use iroh::endpoint::SendStream;
use spoolframe_protocol::codec::write_frame;
use spoolframe_protocol::{Event, Feature, Features};

use crate::announce::{Announced, Told};
pub(crate) use crate::auth::ProfileNews;
use crate::auth::{ProfileListener, ProfileTicket};
use crate::connection_id::ConnectionId;
#[cfg(test)]
use crate::connection_registry::Registration;
use crate::connection_registry::{Entry, Registry};
use crate::connection_users::ConnectionUsers;
use crate::connections::Connections;
use crate::playlists::PlaylistNews;
use crate::principal::Principal;
use crate::store::users::LocalUserId;
use spoolframe_types::MediaId;

use crate::admission::EventStream;

/// The target of the lines `uplink` logged before RFC-016 moved
/// their code here, so a `SPOOLFRAME_LOG` filter or the admin Logs page
/// that names that module still matches them.
const UPLINK_TARGET: &str = "spoolframe_server::uplink";

/// The events stream of each connection that said `Hello`, kept in its
/// [`Registry`] entry.
#[derive(Debug, Clone, Default)]
pub(crate) struct EventStreams(Registry);

/// A connection's events stream, and how many events wait for it.
pub(crate) type Pushing = (EventStream, Arc<Backlog>);

/// The most events waiting for one connection's stream: a client that
/// never reads its events stream holds every write behind flow control,
/// and each waiting event is a task. Past it, events are dropped, but a
/// `ContentChanged`, and each playback's last `PlaybackShare`, are owed
/// instead ([`Backlog::owe`]).
const MAX_WAITING: usize = 32;

/// How many events wait for one stream, and the `ContentChanged` owed to
/// it for those dropped.
#[derive(Debug, Default)]
pub(crate) struct Backlog {
    waiting: std::sync::atomic::AtomicUsize,
    owed: Mutex<Option<Event>>,
    /// The last `PlaybackShare` dropped for each playback: owed as it is,
    /// so a play's share moved, or lifted as it reached the LAN, is never
    /// lost behind a full backlog.
    shares: Mutex<Vec<Event>>,
}

impl Backlog {
    /// A `ContentChanged` dropped past [`MAX_WAITING`] is owed as one
    /// naming everything of its libraries (`every_item`), merged with any
    /// owed already, and written once the stream takes events again: an
    /// app is never left unaware that something changed. False for any
    /// other event but a `PlaybackShare`, the last of which for each
    /// playback is owed, and is dropped.
    fn owe(&self, event: &Event) -> bool {
        if let Event::PlaybackShare { handle, .. } = event {
            let mut shares = self.shares.lock();
            shares.retain(
                |owed| !matches!(owed, Event::PlaybackShare { handle: of, .. } if of == handle),
            );
            shares.push(event.clone());
            return true;
        }
        let Event::ContentChanged { libraries, .. } = event else {
            return false;
        };
        let mut owed = self.owed.lock();
        let mut all = match owed.take() {
            Some(Event::ContentChanged { libraries, .. }) => libraries,
            _ => Vec::new(),
        };
        for library in libraries {
            if !all.contains(library) {
                all.push(library.clone());
            }
        }
        *owed = Some(Event::ContentChanged {
            libraries: all,
            items: Vec::new(),
            every_item: true,
        });
        true
    }

    /// What is owed, taken: the `ContentChanged`, then each playback's
    /// share.
    fn take_owed(&self) -> Vec<Event> {
        let mut owed: Vec<Event> = self.owed.lock().take().into_iter().collect();
        owed.append(&mut self.shares.lock());
        owed
    }

    /// A place in the backlog, or none when [`MAX_WAITING`] already wait.
    fn enter(self: &Arc<Self>) -> Option<Waiting> {
        use std::sync::atomic::Ordering;
        self.waiting
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_WAITING).then_some(n + 1)
            })
            .ok()
            .map(|_| Waiting(Arc::clone(self)))
    }
}

/// One event's place in a [`Backlog`], given back when it is written.
struct Waiting(Arc<Backlog>);

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0
            .waiting
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

impl EventStreams {
    pub(crate) fn new(registry: Registry) -> Self {
        Self(registry)
    }

    /// Keep connection `id`'s stream, `stream`: what is written on it.
    /// `None`, and the stream dropped, once the connection closed.
    pub(crate) fn insert(&self, id: ConnectionId, stream: SendStream) -> Option<EventStream> {
        let stream = Arc::new(tokio::sync::Mutex::new(stream));
        self.0.with(id, |entry| {
            entry.events = Some((stream.clone(), Arc::default()));
        })?;
        Some(stream)
    }

    /// Every stream, taken out: nothing more is written on them but what
    /// the taker writes.
    pub(crate) fn drain(&self) -> Vec<EventStream> {
        self.0.take_events()
    }

    /// Write `event` on connection `id`'s stream, in the background; a
    /// connection gone gets nothing.
    /// Past [`MAX_WAITING`] events waiting for it, the event is dropped.
    pub(crate) fn send(&self, id: ConnectionId, event: Event) {
        self.send_holding(id, event, ());
    }

    /// As [`Self::send`], keeping `held` until the event is written.
    pub(crate) fn send_holding(&self, id: ConnectionId, event: Event, held: impl Send + 'static) {
        let Some((stream, backlog)) = self.get(id) else {
            return;
        };
        let Some(waiting) = backlog.enter() else {
            if !backlog.owe(&event) {
                tracing::debug!(
                    max = MAX_WAITING,
                    "a client takes no events; one more is dropped"
                );
                return;
            }
            // Every write waiting may have ended since it was found full,
            // none then to write what is owed: one more does.
            if let Some(waiting) = backlog.enter() {
                Self::write(stream, backlog, waiting, None, held);
            }
            return;
        };
        Self::write(stream, backlog, waiting, Some(event), held);
    }

    /// Write `event` on `stream` in the background, then whatever is owed
    /// to it once its place is given back: a send owing one after finding
    /// the backlog full is then sure that some write takes it.
    fn write(
        stream: EventStream,
        backlog: Arc<Backlog>,
        waiting: Waiting,
        event: Option<Event>,
        held: impl Send + 'static,
    ) {
        tokio::spawn(async move {
            let _held = held;
            let mut stream = stream.lock().await;
            if let Some(event) = event
                && let Err(e) = write_frame(&mut *stream, &event).await
            {
                tracing::debug!(error = %e, "cannot push an event");
            }
            drop(waiting);
            for owed in backlog.take_owed() {
                if let Err(e) = write_frame(&mut *stream, &owed).await {
                    tracing::debug!(error = %e, "cannot push the changes owed");
                    break;
                }
            }
        });
    }

    fn get(&self, id: ConnectionId) -> Option<Pushing> {
        self.0.with(id, |entry| entry.events.clone()).flatten()
    }

    /// Connection `id`'s stream and `stable_id`, while it has a stream.
    fn get_stable(&self, id: ConnectionId) -> Option<(Pushing, usize)> {
        self.0
            .with(id, |entry| entry.events.clone().map(|e| (e, entry.stable)))
            .flatten()
    }

    fn ids(&self) -> Vec<ConnectionId> {
        self.0.ids_where(|entry| entry.events.is_some())
    }
}

/// What tells signed-in connections where the server is (PX-12).
#[derive(Debug, Clone)]
pub(crate) struct Addresses {
    pub streams: EventStreams,
    pub connections: Connections,
    pub told: Told,
}

impl Addresses {
    /// [`Addresses::tell`] the connection whose `stable_id` is `stable`,
    /// as the connections' kernel names it.
    pub(crate) fn tell_stable(&self, stable: usize) {
        if let Some(id) = self.streams.0.by_stable(stable) {
            self.tell(id);
        }
    }

    /// Push the addresses to connection `id`, in the background, if it has
    /// an events stream and is signed in when its turn comes. A connection
    /// signed out, or gone, gets nothing.
    pub(crate) fn tell(&self, id: ConnectionId) {
        let Some(((stream, backlog), stable)) = self.streams.get_stable(id) else {
            return;
        };
        // The addresses are pushed whole each time: one dropped while the
        // client takes no events is told again at the next change.
        let Some(waiting) = backlog.enter() else {
            return;
        };
        let this = self.clone();
        tokio::spawn(async move {
            let _waiting = waiting;
            let mut stream = stream.lock().await;
            if !this.connections.is_signed_in(stable) {
                return;
            }
            let told = this.told.clone();
            let Ok(event) =
                tokio::task::spawn_blocking(move || server_addresses(told.announced())).await
            else {
                return;
            };
            if let Err(e) = write_frame(&mut *stream, &event).await {
                tracing::debug!(error = %e, "cannot push the server's addresses");
            }
        });
    }

    /// Push them to every signed-in connection.
    fn tell_everyone(&self) {
        for id in self.streams.ids() {
            self.tell(id);
        }
    }

    /// Push them to every signed-in connection each time what is told
    /// changes: an interface came up or went down. Runs until the endpoint
    /// closes.
    pub(crate) async fn tell_changes(self) {
        let mut changes = self.told.changes();
        let mut last = self.current().await;
        while changes.recv().await.is_some() {
            let now = self.current().await;
            if now != last {
                tracing::info!(?now, "the server's addresses changed; telling the devices");
                last = now;
                self.tell_everyone();
            }
        }
    }

    async fn current(&self) -> Option<Event> {
        let told = self.told.clone();
        tokio::task::spawn_blocking(move || server_addresses(told.announced()))
            .await
            .ok()
    }
}

/// The event that tells a device where the server is.
fn server_addresses(
    Announced {
        addrs,
        relays,
        lookup,
    }: Announced,
) -> Event {
    Event::ServerAddresses {
        addrs,
        relays,
        lookup,
    }
}

/// The next of `news`, or `None` once it ends; news missed while the
/// teller lagged is let go, as `what` went untold.
async fn next_news<T: Clone>(
    news: &mut tokio::sync::broadcast::Receiver<T>,
    what: &str,
) -> Option<T> {
    use tokio::sync::broadcast::error::RecvError;
    loop {
        match news.recv().await {
            Ok(told) => return Some(told),
            Err(RecvError::Lagged(missed)) => tracing::debug!(missed, "{what} went untold"),
            Err(RecvError::Closed) => return None,
        }
    }
}

/// Tell each change to a user's watch state that clients show
/// ([`crate::watch::WatchChange::shown`]) to the user's connections with
/// `spoolframe:october-2026` on, but the one it came through, until
/// `news` ends.
pub(crate) async fn tell_watch_news(
    mut news: tokio::sync::broadcast::Receiver<crate::watch::WatchChange>,
    users: ConnectionUsers,
    features: ConnectionFeatures,
    streams: EventStreams,
) {
    while let Some(told) = next_news(&mut news, "watch changes").await {
        if !told.shown || told.items.is_empty() {
            continue;
        }
        for id in users.of(&told.principal) {
            if Some(id) != told.from && features.has(id, Feature::October2026) {
                streams.send(
                    id,
                    Event::WatchChanged {
                        items: told.items.clone(),
                    },
                );
            }
        }
    }
}

/// The connections told of playlist changes (PX-40) to what each user
/// they act as ([`ConnectionUsers`]) sees.
#[derive(Debug, Clone)]
pub(crate) struct PlaylistListeners(Registry);

impl PlaylistListeners {
    pub(crate) fn new(registry: Registry) -> Self {
        Self(registry)
    }

    pub(crate) fn note(&self, id: ConnectionId) {
        self.0.with(id, |entry| entry.playlists = true);
    }

    /// The event of `news` for each listening connection concerned.
    fn events(&self, news: &PlaylistNews) -> Vec<(ConnectionId, Event)> {
        let users = self.0.users();
        self.0
            .ids_where(|entry| entry.playlists)
            .into_iter()
            .filter_map(|id| playlist_event(news, &users.who(id)).map(|event| (id, event)))
            .collect()
    }
}

/// The event `news` is for a connection whose users are `who`, if any: a
/// playlist one of them sees now changed; one some saw is gone to all of
/// them; the pins of one of them changed.
fn playlist_event(news: &PlaylistNews, who: &[Principal]) -> Option<Event> {
    match news {
        PlaylistNews::Playlist {
            id,
            revision,
            before,
            after,
        } => {
            let sees = |seen: &Option<crate::playlists::Seen>| {
                seen.as_ref()
                    .is_some_and(|seen| who.iter().any(|p| seen.sees(*p)))
            };
            if sees(after) {
                Some(Event::PlaylistChanged {
                    id: id.clone().into(),
                    revision: *revision,
                })
            } else if sees(before) {
                Some(Event::PlaylistGone {
                    id: id.clone().into(),
                })
            } else {
                None
            }
        }
        PlaylistNews::Pins { principal } => who.contains(principal).then_some(Event::PinsChanged),
        // For music downloads: [`tell_liked_news`].
        PlaylistNews::Liked { .. } => None,
    }
}

/// Tell each listening connection of the playlist changes it is concerned
/// with, as they are made, until the playlists' news ends.
pub(crate) async fn tell_playlist_news(
    mut news: tokio::sync::broadcast::Receiver<PlaylistNews>,
    listeners: PlaylistListeners,
    streams: EventStreams,
) {
    while let Some(told) = next_news(&mut news, "playlist changes").await {
        for (id, event) in listeners.events(&told) {
            streams.send(id, event);
        }
    }
}

/// The items each connection asked about, newest last, each with what it
/// was noted with (`P`): at most `CAP` a connection, the oldest let go.
/// Kept in the connection's [`Registry`] entry, in the list `of` picks.
#[derive(Debug)]
pub(crate) struct ItemsByConnection<P, const CAP: usize> {
    registry: Registry,
    of: fn(&mut Entry) -> &mut Noted<P>,
}

/// One connection's items, newest last.
pub(crate) type Noted<P> = VecDeque<(MediaId, P)>;

impl<P, const CAP: usize> Clone for ItemsByConnection<P, CAP> {
    fn clone(&self) -> Self {
        Self {
            registry: self.registry.clone(),
            of: self.of,
        }
    }
}

impl<P: Clone, const CAP: usize> ItemsByConnection<P, CAP> {
    /// The items kept in the list `of` picks of each entry of `registry`.
    pub(crate) fn of(registry: Registry, of: fn(&mut Entry) -> &mut Noted<P>) -> Self {
        Self { registry, of }
    }

    /// Connection `id` asked about `item`, noted `with`.
    pub(crate) fn note(&self, id: ConnectionId, item: &MediaId, with: P) {
        self.registry.with(id, |entry| {
            let items = (self.of)(entry);
            items.retain(|(i, _)| i != item);
            if items.len() == CAP {
                items.pop_front();
            }
            items.push_back((item.clone(), with));
        });
    }

    /// Forget what each of `ids` asked about.
    pub(crate) fn forget(&self, ids: impl IntoIterator<Item = ConnectionId>) {
        for id in ids {
            self.registry.with(id, |entry| (self.of)(entry).clear());
        }
    }

    /// Forget what every connection asked about.
    pub(crate) fn forget_all(&self) {
        self.registry.each(|_, entry| (self.of)(entry).clear());
    }

    /// The connections that asked about `item`.
    pub(crate) fn of_item(&self, item: &MediaId) -> Vec<ConnectionId> {
        let mut asked = Vec::new();
        self.registry.each(|id, entry| {
            if (self.of)(entry).iter().any(|(i, _)| i == item) {
                asked.push(id);
            }
        });
        asked
    }

    /// What connection `id` asked about, oldest first.
    pub(crate) fn of_connection(&self, id: ConnectionId) -> Vec<(MediaId, P)> {
        self.registry
            .with(id, |entry| (self.of)(entry).iter().cloned().collect())
            .unwrap_or_default()
    }
}

/// The items each connection asked the tracks of or plays (PX-03): who
/// to tell when one of their subtitles is timed anew. Noted once the
/// request was served, so the items it asked about, it could see then.
pub(crate) type SubtitleListeners = ItemsByConnection<(), MAX_WATCHED>;

impl SubtitleListeners {
    pub(crate) fn new(registry: Registry) -> Self {
        Self::of(registry, |entry| &mut entry.subtitles)
    }
}

/// The most items one connection is told of: a few screens of a browse.
const MAX_WATCHED: usize = 64;

/// Tell each connection that asked about an item of its subtitles' timing
/// changes, as they are made, until the news ends.
pub(crate) async fn tell_subtitle_news(
    mut news: tokio::sync::broadcast::Receiver<crate::subtitle_sync::TimingNews>,
    listeners: SubtitleListeners,
    streams: EventStreams,
) {
    while let Some(told) = next_news(&mut news, "subtitle timing changes").await {
        for id in listeners.of_item(&told.id) {
            streams.send(
                id,
                Event::SubtitleTimingChanged {
                    id: told.id.clone(),
                    track: told.track,
                    timing: told.timing.clone(),
                },
            );
        }
    }
}

/// The connections that named the experimental `federation` feature
/// (P8-02): told when the paired servers' libraries change.
#[derive(Debug, Clone, Default)]
pub(crate) struct FederationListeners(Registry);

impl FederationListeners {
    pub(crate) fn new(registry: Registry) -> Self {
        Self(registry)
    }

    pub(crate) fn note(&self, id: ConnectionId) {
        self.0.with(id, |entry| entry.federation = true);
    }

    fn ids(&self) -> Vec<ConnectionId> {
        self.0.ids_where(|entry| entry.federation)
    }
}

/// The regular features each connection has on: those its `Hello` named
/// that this server has, agreed once, at the `Hello`.
#[derive(Debug, Clone, Default)]
pub(crate) struct ConnectionFeatures(Registry);

impl ConnectionFeatures {
    pub(crate) fn new(registry: Registry) -> Self {
        Self(registry)
    }

    pub(crate) fn note(&self, id: ConnectionId, features: Features) {
        self.0.with(id, |entry| entry.features = Some(features));
    }

    pub(crate) fn get(&self, id: ConnectionId) -> Option<Features> {
        self.0.with(id, |entry| entry.features).flatten()
    }

    /// Whether `feature` is on for connection `id`.
    pub(crate) fn has(&self, id: ConnectionId, feature: Feature) -> bool {
        self.get(id).is_some_and(|on| on.contains(feature))
    }
}

/// Tell each connection that named the `federation` feature that the
/// libraries changed, each time `news` says so, until it ends.
pub(crate) async fn tell_libraries_news(
    mut news: tokio::sync::broadcast::Receiver<()>,
    listeners: FederationListeners,
    streams: EventStreams,
) {
    while next_news(&mut news, "library changes").await.is_some() {
        for id in listeners.ids() {
            streams.send(id, Event::LibrariesChanged);
        }
    }
}

/// Tell the connections of whoever a source's sharing change touched
/// (P9-12) that their libraries changed: `LibrariesChanged`, so they ask
/// `Libraries` again. Every connection when it was shared with or taken
/// from everyone; an admin's too, though they see it as before, as a
/// connection acting for several people cannot be told for one alone.
pub(crate) async fn tell_sharing_news(
    mut news: tokio::sync::broadcast::Receiver<crate::sharing::Affected>,
    users: ConnectionUsers,
    streams: EventStreams,
) {
    while let Some(affected) = next_news(&mut news, "sharing changes").await {
        for id in affected_connections(&affected, &users) {
            streams.send(id, Event::LibrariesChanged);
        }
    }
}

/// The connections whose libraries `affected` touched: every one that
/// acts as someone, or those of the people named.
pub(crate) fn affected_connections(
    affected: &crate::sharing::Affected,
    users: &ConnectionUsers,
) -> HashSet<ConnectionId> {
    use crate::sharing::Affected;
    match affected {
        Affected::Everyone => users.all().into_iter().collect(),
        Affected::Some(people) => people.iter().flat_map(|p| users.of(p)).collect(),
    }
}

/// The connections told when a download of a user they act
/// as ([`ConnectionUsers`]) moves (PX-38). Only their own: a download is
/// its user's business. The same are told of their user's likes (PX-51,
/// [`tell_liked_news`]).
#[derive(Debug, Clone)]
pub(crate) struct DownloadListeners(Registry);

impl DownloadListeners {
    pub(crate) fn new(registry: Registry) -> Self {
        Self(registry)
    }

    pub(crate) fn note(&self, id: ConnectionId) {
        self.0.with(id, |entry| entry.downloads = true);
    }

    /// The listening connections that act as `principal`.
    fn of(&self, principal: &Principal) -> Vec<ConnectionId> {
        let mut ids = self.0.users().of(principal);
        ids.retain(|id| self.0.with(*id, |entry| entry.downloads) == Some(true));
        ids
    }
}

/// Tell each connection of a download's user of its moves, as the
/// downloads tell them (a progress once per percent or every 2 s), until
/// they end.
pub(crate) async fn tell_download_news(
    mut news: tokio::sync::broadcast::Receiver<crate::downloads::DownloadChange>,
    listeners: DownloadListeners,
    streams: EventStreams,
) {
    while let Some(told) = next_news(&mut news, "download changes").await {
        let Ok(principal) = told.principal.parse::<Principal>() else {
            continue;
        };
        let connections = listeners.of(&principal);
        if connections.is_empty() {
            continue;
        }
        let state = told.state.to_wire();
        for id in connections {
            streams.send(
                id,
                Event::DownloadChanged {
                    id: told.id.clone().into(),
                    state: state.clone(),
                },
            );
        }
    }
}

/// Tell each connection of a user when they like or unlike a track
/// (PX-51): a device that downloaded
/// Liked asks what it holds now. Until the playlists' news ends.
pub(crate) async fn tell_liked_news(
    mut news: tokio::sync::broadcast::Receiver<PlaylistNews>,
    listeners: DownloadListeners,
    streams: EventStreams,
) {
    while let Some(told) = next_news(&mut news, "liked changes").await {
        let PlaylistNews::Liked { principal } = told else {
            continue;
        };
        for id in listeners.of(&principal) {
            streams.send(id, Event::LikedChanged);
        }
    }
}

/// Tell each playback whose share of the uplink changed its new share
/// on its connection's events stream, until `uplink` is dropped.
pub(crate) async fn tell_shares(
    uplink: std::sync::Weak<crate::uplink::Uplink>,
    streams: EventStreams,
) {
    while let Some(told) = crate::uplink::next_shares(&uplink).await {
        for t in told {
            tracing::info!(
                target: UPLINK_TARGET,
                connection = %t.connection,
                max_bitrate = t.max_bitrate,
                "a WAN playback's share of the uplink changed; telling its device"
            );
            streams.send(
                t.connection,
                spoolframe_protocol::Event::PlaybackShare {
                    handle: spoolframe_protocol::PlaybackHandle::from(t.handle),
                    max_bitrate: t.max_bitrate,
                },
            );
        }
    }
}

/// The event `news` is.
fn profile_event(news: &ProfileNews) -> Event {
    let user = spoolframe_protocol::UserId::from(Principal::LocalUser(news.user()).to_string());
    match news {
        ProfileNews::Removed { .. } => Event::ProfileRemoved { user },
        ProfileNews::PinChanged { required, .. } => Event::PinChanged {
            user,
            required: *required,
        },
    }
}

/// What tells connections of their users' profiles: the client
/// protocol's.
#[derive(Debug, Clone)]
pub(crate) struct ProfileTeller {
    pub users: ConnectionUsers,
    /// Told only where `spoolframe:october-2026` is on.
    pub features: ConnectionFeatures,
    pub connections: Connections,
    pub streams: EventStreams,
}

/// One connection a [`ProfileReached`] tells, held open until it is.
struct Reached {
    id: ConnectionId,
    endpoint: Option<iroh::EndpointId>,
    streams: EventStreams,
    _open: Option<crate::admission::Answering>,
}

/// The connections a change to a user's profile is to be told to, found
/// before the change: one that ends their sessions forgets who those
/// connections act as, and signs a device out, closing its connection.
/// Each is held open until told, or the ticket is dropped.
struct ProfileReached(Vec<Reached>);

impl ProfileTicket for ProfileReached {
    /// Tell `news` to the connections found, but the one that made it;
    /// of one device, only that device's.
    fn tell(self: Box<Self>, news: &ProfileNews) {
        let event = profile_event(news);
        // Of one device, its endpoint; text that names none matches no
        // connection.
        let only = news
            .device()
            .map(|device| device.parse::<iroh::EndpointId>().ok());
        for reached in self.0 {
            if news.except() == Some(reached.id) {
                continue;
            }
            if let Some(only) = only
                && (only.is_none() || reached.endpoint != only)
            {
                continue;
            }
            let (streams, id) = (reached.streams.clone(), reached.id);
            streams.send_holding(id, event.clone(), reached);
        }
    }
}

impl ProfileListener for ProfileTeller {
    /// The connections acting as `user` now that named
    /// `spoolframe:october-2026`, each held open.
    fn ticket(&self, user: LocalUserId) -> Box<dyn ProfileTicket> {
        let principal = Principal::LocalUser(user);
        let mut reached = Vec::new();
        for id in self.users.of(&principal) {
            // One with no events stream is told nothing.
            let Some((_, stable)) = self.streams.get_stable(id) else {
                continue;
            };
            if !self.features.has(id, Feature::October2026) {
                continue;
            }
            reached.push(Reached {
                id,
                endpoint: self.connections.endpoint(stable),
                streams: self.streams.clone(),
                _open: self.connections.keep_open(stable),
            });
        }
        Box::new(ProfileReached(reached))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spoolframe_protocol::SessionId;

    /// A connection opened on `registry`, kept while its registration
    /// is.
    fn open(registry: &Registry) -> (ConnectionId, Registration) {
        let id = ConnectionId::next();
        (id, registry.register(id, 0))
    }

    /// The task that tells shares ends once its uplink is dropped, and
    /// does not keep it alive (review 2026-10-11 L45).
    #[tokio::test]
    async fn telling_shares_ends_with_the_uplink() {
        use crate::uplink::Uplink;
        use std::time::Duration;
        let uplink = Arc::new(Uplink::default());
        let task = tokio::spawn(tell_shares(
            Arc::downgrade(&uplink),
            EventStreams::default(),
        ));
        tokio::task::yield_now().await;
        let weak = Arc::downgrade(&uplink);
        drop(uplink);
        assert!(weak.upgrade().is_none(), "the task held the uplink");
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the task ended")
            .unwrap();
    }

    /// PX-38: a download's moves go to its user's listening connections
    /// alone, and to none once they close.
    #[test]
    fn download_listeners_hear_of_their_own_user_s_downloads() {
        let registry = Registry::default();
        let listeners = DownloadListeners::new(registry.clone());
        let (alice, bob) = (principal(1), principal(2));
        let ((one, _one), (two, two_open), (three, _three)) =
            (open(&registry), open(&registry), open(&registry));
        registry.note_user(one, &session(1), alice, false);
        registry.note_user(two, &session(2), bob, false);
        registry.note_user(two, &session(3), alice, false);
        registry.note_user(three, &session(4), alice, false);
        listeners.note(one);
        listeners.note(two);
        let mut of_alice = listeners.of(&alice);
        of_alice.sort();
        assert_eq!(of_alice, [one, two], "three is not listening");
        drop(two_open);
        assert!(listeners.of(&bob).is_empty());
    }

    /// Review 2026-10-20, finding 6: a connection that signed out as alice
    /// and in as bob is told neither of alice's playlists nor her pins.
    #[test]
    fn a_connection_signed_out_of_a_user_is_told_none_of_their_playlists() {
        let registry = Registry::default();
        let listeners = PlaylistListeners::new(registry.clone());
        let (alice, bob) = (principal(1), principal(2));
        let (one, _open) = open(&registry);
        registry.note_user(one, &session(1), alice, false);
        listeners.note(one);
        registry.users().forget(session(1).expose());
        registry.note_user(one, &session(2), bob, false);
        let hers = crate::playlists::Seen::for_tests(alice, false, &[]);
        let changed = PlaylistNews::Playlist {
            id: "p".into(),
            revision: 2,
            before: Some(hers.clone()),
            after: Some(hers),
        };
        let pins = PlaylistNews::Pins { principal: alice };
        assert_eq!(
            (listeners.events(&changed), listeners.events(&pins)),
            (vec![], vec![])
        );
    }

    fn session(n: u8) -> SessionId {
        SessionId::from(format!("session-{n}"))
    }

    fn item(n: u32) -> MediaId {
        format!("plex:movie:{n}").parse().unwrap()
    }

    /// PX-03: a connection is told of the items it asked about, the last
    /// [`MAX_WATCHED`] of them; one that closed, of none.
    #[test]
    fn subtitle_listeners_hear_of_the_items_they_asked_about() {
        let registry = Registry::default();
        let listeners = SubtitleListeners::new(registry.clone());
        let ((one, _one), (two, two_open)) = (open(&registry), open(&registry));
        listeners.note(one, &item(1), ());
        listeners.note(two, &item(1), ());
        listeners.note(two, &item(2), ());
        assert_eq!(listeners.of_item(&item(2)), [two]);
        let mut both = listeners.of_item(&item(1));
        both.sort();
        assert_eq!(both, [one, two]);
        for n in 10..10 + MAX_WATCHED as u32 {
            listeners.note(one, &item(n), ());
        }
        assert!(listeners.of_item(&item(1)) == [two], "the oldest is let go");
        drop(two_open);
        assert!(listeners.of_item(&item(2)).is_empty());
    }

    /// The review of 0.22: what a request's task notes of its connection
    /// after the connection closed (its task runs on, detached) brings
    /// back none of it: not its listeners, features or items, and not who
    /// it acted as.
    #[test]
    fn a_write_after_its_connection_closed_keeps_nothing() {
        let registry = Registry::default();
        let alice = principal(1);
        let (gone, open_until) = open(&registry);
        drop(open_until);
        PlaylistListeners::new(registry.clone()).note(gone);
        DownloadListeners::new(registry.clone()).note(gone);
        FederationListeners::new(registry.clone()).note(gone);
        ConnectionFeatures::new(registry.clone()).note(gone, Features::all());
        SubtitleListeners::new(registry.clone()).note(gone, &item(1), ());
        registry.note_user(gone, &session(1), alice, false);
        registry.set_locked(gone, session(1).expose(), true);
        assert!(registry.with(gone, |_| ()).is_none(), "no entry made again");
        assert!(registry.users().who(gone).is_empty());
        assert!(registry.users().of(&alice).is_empty());
    }

    /// The review of 0.22: a connection opened after another closed is
    /// told nothing of what the other listened to, nor as whom, though a
    /// late write of the other's landed between them.
    #[test]
    fn a_new_connection_sees_none_of_an_old_one_s() {
        let registry = Registry::default();
        let alice = principal(1);
        let playlists = PlaylistListeners::new(registry.clone());
        let downloads = DownloadListeners::new(registry.clone());
        let features = ConnectionFeatures::new(registry.clone());
        let subtitles = SubtitleListeners::new(registry.clone());
        let (old, old_open) = open(&registry);
        registry.note_user(old, &session(1), alice, false);
        playlists.note(old);
        downloads.note(old);
        features.note(old, Features::all());
        subtitles.note(old, &item(1), ());
        drop(old_open);
        registry.note_user(old, &session(1), alice, false);
        playlists.note(old);
        let (new, _new_open) = open(&registry);
        assert!(registry.users().who(new).is_empty());
        assert!(registry.users().of(&alice).is_empty());
        assert_eq!(features.get(new), None);
        assert!(downloads.of(&alice).is_empty());
        assert!(subtitles.of_item(&item(1)).is_empty());
        let pins = PlaylistNews::Pins { principal: alice };
        assert!(playlists.events(&pins).is_empty());
    }

    /// A stream with [`MAX_WAITING`] events waiting takes no more until
    /// one is written.
    #[test]
    fn a_backlog_holds_at_most_max_waiting() {
        let backlog = Arc::new(Backlog::default());
        let held: Vec<Waiting> = (0..MAX_WAITING)
            .map(|_| backlog.enter().expect("room"))
            .collect();
        assert!(backlog.enter().is_none());
        drop(held);
        assert!(backlog.enter().is_some());
    }

    /// A `ContentChanged` past [`MAX_WAITING`] is not lost: everything of
    /// the libraries of those dropped is owed, once; any other event is
    /// dropped.
    #[test]
    fn a_content_change_past_the_backlog_is_owed_as_everything() {
        let backlog = Backlog::default();
        let changed = |library: &str, item: &str| Event::ContentChanged {
            libraries: vec![library.parse().unwrap()],
            items: vec![item.parse().unwrap()],
            every_item: false,
        };
        assert!(backlog.owe(&changed("plex:2", "plex:movie:1")));
        assert!(backlog.owe(&changed("plex:3", "plex:movie:2")));
        assert!(backlog.owe(&changed("plex:2", "plex:movie:3")));
        assert!(!backlog.owe(&Event::ShuttingDown));
        assert_eq!(
            backlog.take_owed(),
            vec![Event::ContentChanged {
                libraries: vec!["plex:2".parse().unwrap(), "plex:3".parse().unwrap()],
                items: Vec::new(),
                every_item: true,
            }]
        );
        assert_eq!(backlog.take_owed(), Vec::new());
    }

    /// A play's share past [`MAX_WAITING`] is not lost: the last told for
    /// each playback is owed, the lift onto the LAN (no share) among them.
    #[test]
    fn a_share_past_the_backlog_is_owed_the_last_for_each_playback() {
        let backlog = Backlog::default();
        let share = |handle: &str, max_bitrate| Event::PlaybackShare {
            handle: spoolframe_protocol::PlaybackHandle::from(handle),
            max_bitrate,
        };
        assert!(backlog.owe(&share("a", Some(4_000_000))));
        assert!(backlog.owe(&share("b", Some(2_000_000))));
        assert!(backlog.owe(&share("a", None)));
        assert_eq!(
            backlog.take_owed(),
            vec![share("b", Some(2_000_000)), share("a", None)]
        );
        assert_eq!(backlog.take_owed(), Vec::new());
    }

    fn principal(n: u128) -> Principal {
        Principal::LocalUser(crate::store::users::LocalUserId::from_uuid(
            uuid::Uuid::from_u128(n),
        ))
    }

    #[test]
    fn a_playlist_change_is_told_to_who_sees_it_and_its_loss_to_who_saw_it() {
        let (alice, bob, carol) = (principal(1), principal(2), principal(3));
        let shared = crate::playlists::Seen::for_tests(alice, false, &[bob]);
        let personal = crate::playlists::Seen::for_tests(alice, false, &[]);
        let unshared = PlaylistNews::Playlist {
            id: "p".into(),
            revision: 4,
            before: Some(shared),
            after: Some(personal),
        };
        assert_eq!(
            playlist_event(&unshared, &[alice]),
            Some(Event::PlaylistChanged {
                id: "p".into(),
                revision: 4
            })
        );
        assert_eq!(
            playlist_event(&unshared, &[bob]),
            Some(Event::PlaylistGone { id: "p".into() })
        );
        assert_eq!(playlist_event(&unshared, &[carol]), None);
        // A connection Bob and Alice both use sees it still.
        assert!(matches!(
            playlist_event(&unshared, &[bob, alice]),
            Some(Event::PlaylistChanged { .. })
        ));
        let pins = PlaylistNews::Pins { principal: bob };
        assert_eq!(playlist_event(&pins, &[bob]), Some(Event::PinsChanged));
        assert_eq!(playlist_event(&pins, &[alice]), None);
    }

    /// PX-43: Liked and All are told of as any playlist is.
    #[test]
    fn a_builtin_s_change_is_told_to_its_owner() {
        let alice = principal(1);
        let mut liked = crate::playlists::Seen::for_tests(alice, false, &[]);
        liked.builtin = true;
        let changed = PlaylistNews::Playlist {
            id: "liked".into(),
            revision: 2,
            before: Some(liked.clone()),
            after: Some(liked),
        };
        assert_eq!(
            playlist_event(&changed, &[alice]),
            Some(Event::PlaylistChanged {
                id: "liked".into(),
                revision: 2
            })
        );
    }
}
