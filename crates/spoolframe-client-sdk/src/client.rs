//! This device: its identity and its endpoint.

use parking_lot::Mutex;
use spoolframe_protocol::UserId;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use iroh::endpoint::{QuicTransportConfig, presets};
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayMap, RelayMode, RelayUrl, SecretKey, TransportAddr,
};
use iroh_mdns_address_lookup::MdnsAddressLookup;
use std::time::{Duration, SystemTime};

use spoolframe_protocol::{
    EndpointKey, Feature, Features, FinishPasskeySignIn, LoginPassword, PasskeyRequest, Reply,
    Request, Response, ServerId, SessionId, TrustedProfile, device_sign_in, fingerprint, lan,
};
use spoolframe_types::{ClientCapabilities, Platform, serde_time};

use crate::connection::{ServerConnection, Timeouts};
use crate::discovery::{Discovery, Heard};
use crate::error::SdkError;
use crate::link::{ConnectionPath, Link, SignOutWatch, StateWatch};
use crate::portable::{Portable, PortableUserId};
use crate::reachability::{
    self, DialReport, DialStage, KnownPath, LivePath, PathKind, ReachLog, Reachability,
};
use crate::relay_policy::{RelayFiltered, RelayPolicy};
use crate::servers::{self, SavedServer, ServerEntry};
use crate::session::{self, SavedProfile, Session, SignInMethod, StoredSession};
use crate::storage::{Storage, StorageError, keys};
use spoolframe_protocol::federation::FederationToken;
use spoolframe_protocol::policy::retry_safe;
use spoolframe_protocol::rpc::{OPERATION_WINDOW_MS, Operation, RpcRequest};
pub use spoolframe_protocol::trace::TraceParent;

/// How often the endpoint sends a QUIC keep-alive on an idle connection
/// (iroh's own default, made explicit: the idle timeout below needs it).
const KEEP_ALIVE: Duration = Duration::from_secs(5);
/// How long a connection may hear nothing from the server before QUIC
/// closes it: six keep-alives unanswered. 30 s, iroh's default and its
/// limit for a path through a relay, so a connection that has only a
/// relay left, or an app suspended a little while, is not dropped before
/// its path is. The lower of this and the
/// server's own limit applies.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// How much the server may send on one stream before this device reads
/// it: 16 MiB. A download asks for 8 MiB a read, so a whole read is in
/// flight at once and the server never waits on credit in the middle of
/// one (FD-100: at 2 MiB it stalled four times a read, for seconds on a
/// slow path). It is about 450 Mbit/s per stream at 300 ms, a relay's or
/// another continent's, and the same as a server's own window when it
/// plays from a paired server.
///
/// It is a limit, not an allocation: bytes are held only while a stream
/// is not read, as when a player's buffer is ahead. A 32-bit TV that
/// reads what it asks for holds little more than a read.
///
/// A window this large holds many packets unread, and noq-proto (1.5 on,
/// noq#866) still closes a stream that holds more than 1,024 separate
/// spans of them. Spread loss opens one hole per lost packet until its
/// resend comes, so it is the loss rate that matters. With the window in
/// flight and a 50 or 150 ms round trip, 16 MiB held 20 % spread loss and
/// a burst of 100 lost packets, and failed only at 25 to 33 %; 8 MiB failed
/// at 50 % (`tests/it/stream_window.rs`).
pub const STREAM_WINDOW: u32 = 16 << 20;

/// How much the server may send on all of a connection's streams
/// together before this device reads it: 64 MiB, four streams' windows
/// ([`STREAM_WINDOW`]). A device reads a download, a playback's media and
/// a subtitle or two at once, each a stream, so four keep each of them
/// at its full window. Past that, what is not read waits on the server,
/// not here: QUIC's own default is no bound, so a few streams left unread
/// would each hold a whole window. On a 32-bit TV that bound is what
/// matters.
pub const CONNECTION_WINDOW: u32 = 4 * STREAM_WINDOW;

/// The QUIC transport the SDK's endpoint takes.
fn transport_config() -> QuicTransportConfig {
    QuicTransportConfig::builder()
        .keep_alive_interval(KEEP_ALIVE)
        .stream_receive_window(STREAM_WINDOW.into())
        .receive_window(CONNECTION_WINDOW.into())
        .max_idle_timeout(Some(
            IDLE_TIMEOUT
                .try_into()
                .expect("30 s is a valid idle timeout"),
        ))
        .build()
}

type RevisionState = Arc<tokio::sync::Mutex<Option<u64>>>;
type PlaybackKey = (EndpointId, String, String);

/// What the app says about this device and itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// What the device calls itself (a hostname, "Living room TV"); shown
    /// in the server's session lists.
    pub name: String,
    /// The app, e.g. `spoolframe-linux`, and its version.
    pub client_name: String,
    pub client_version: String,
    /// What kind of client the app is: the server shows it in device and
    /// session lists ("Linux app", "Apple TV app").
    pub platform: Platform,
    /// What this device can play, from its decoders.
    pub capabilities: ClientCapabilities,
}

/// A sign-in of this device waiting for approval on another.
#[derive(Clone, PartialEq, Eq)]
pub struct DeviceSignIn {
    /// The server's key.
    pub server: EndpointKey,
    /// The code as typed (`BCDFGHJK`).
    pub code: String,
    /// The code as shown, large: `BCDF-GHJK`.
    pub display_code: String,
    /// What to show as a QR code for a phone with the Spoolframe app:
    /// `spoolframe://approve?server=…&code=…`.
    pub link: String,
    /// What to show as a QR code for any phone: the page of the server's
    /// web UI that approves this code, which its camera opens in a browser
    /// (`https://media.example.org/auth/device?code=BCDFGHJK`). `None` if
    /// the server's web UI has no public URL: then only `link` and the
    /// code typed by hand can approve.
    pub web_url: Option<String>,
    /// How long it can be approved, from when it began.
    pub expires_in: Duration,
    /// It asked to be remembered: the approver decides, and the
    /// session it brings says what they chose ([`Session::remembered`]).
    pub remember: bool,
    /// Only this device can collect the session with it.
    request: String,
}

impl std::fmt::Debug for DeviceSignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceSignIn")
            .field("server", &self.server)
            .field("code", &self.display_code)
            .field("expires_in", &self.expires_in)
            .finish_non_exhaustive()
    }
}

/// How [`Client::open_with_options`] opens this device. The default is
/// what [`Client::open`] does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientOptions {
    /// How long requests wait for answers.
    pub timeouts: Timeouts,
    /// Listen for servers on the LAN (mDNS). On by default. Off, nothing
    /// is heard: [`Client::servers`] lists the saved servers only, and a
    /// server is dialled only at the addresses saved for it or given with
    /// [`Client::add_address`]. For tests, and for any app that must not
    /// depend on what else is on the network.
    pub lan_discovery: bool,
    /// Reach a server through the relays it told this device of, in an
    /// invite or its addresses, when it cannot be dialled
    /// directly. On by default. Off, a server is reached only at its
    /// addresses and no relay is contacted for it, unless the server has a
    /// choice of its own ([`Client::set_server_relays`]; redeeming or
    /// saving an invite whose link names relays chooses them: accepting
    /// the invite is consent to that server's relays). The value at open:
    /// [`Client::set_relays`] changes it while running. The SDK does not
    /// save it; the app keeps the user's switch and passes it here.
    pub relays: bool,
    /// The experimental features to ask every server for, in each
    /// connection's `Hello`; none by default. Whether a server
    /// turned one on is [`crate::Session::experimental`].
    pub experimental: crate::Experimental,
    /// The regular features to name in each connection's `Hello`
    /// ([`spoolframe_protocol::features`]): [`default_features`] by
    /// default, every one this SDK knows but those an app opts in to. A
    /// server answers a feature's requests and sends its events only to a
    /// connection that named it; whether it is on is
    /// [`crate::Session::has_feature`].
    pub features: Features,
    /// Where downloads are kept ([`Client::downloads`]); none by
    /// default, and then nothing is downloaded. The client's download
    /// manager runs with one. iOS: a directory in Application Support,
    /// excluded from backup by the app; Linux:
    /// `$XDG_DATA_HOME/spoolframe/downloads`.
    pub downloads_dir: Option<std::path::PathBuf>,
    /// Keep catalog reads in memory and answer them at once, read again
    /// behind them once old (see [`crate::Session::catalog_changes`]).
    /// Off (`None`) by default: an app with a cache of its own would read
    /// twice.
    pub catalog_cache: Option<crate::CacheConfig>,
    /// The device's language, as BCP 47 (`en-US`), sent in each
    /// connection's `Hello`: what a saved `device` in track preferences
    /// stands for. It chooses nothing by itself.
    pub language: Option<String>,
    /// Where each request's trace comes from: the app's current span,
    /// as a W3C traceparent, sent with the request so the server's span
    /// of it is that span's child. Media reads (a range of a direct
    /// play's file, a progressive conversion's output, an HLS segment)
    /// carry it too, asked as each read is sent. None by default, and then no trace
    /// is sent. The SDK makes no trace of its own: a parent the app
    /// never exports would leave the server's spans under one that
    /// does not exist.
    pub trace: Option<TraceSource>,
}

/// Where an app's current trace comes from ([`ClientOptions::trace`]):
/// called in the SDK's span of each request, so an app that exports
/// spans (`tracing-opentelemetry`) answers with that span's context.
/// The SDK itself has no OpenTelemetry in it. Called on the SDK's
/// runtime, in the task that makes the request, before the request takes
/// the playback revision lock; other SDK locks may be held. It must
/// return immediately and not call into the SDK.
#[derive(Clone)]
pub struct TraceSource(Arc<dyn Fn() -> Option<TraceParent> + Send + Sync>);

impl TraceSource {
    pub fn new(current: impl Fn() -> Option<TraceParent> + Send + Sync + 'static) -> Self {
        Self(Arc::new(current))
    }

    /// The trace a request made now is part of.
    pub(crate) fn current(&self) -> Option<String> {
        (self.0)().map(|parent| parent.to_string())
    }
}

impl std::fmt::Debug for TraceSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TraceSource")
    }
}

/// The same source, not one that answers the same.
impl PartialEq for TraceSource {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for TraceSource {}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            timeouts: Timeouts::default(),
            lan_discovery: true,
            relays: true,
            experimental: crate::Experimental::default(),
            features: default_features(),
            downloads_dir: None,
            catalog_cache: None,
            language: None,
            trace: None,
        }
    }
}

impl ClientOptions {
    /// These options with the catalog cache on, as `config` sets it.
    pub fn catalog_cache(mut self, config: crate::CacheConfig) -> Self {
        self.catalog_cache = Some(config);
        self
    }

    /// These options naming `spoolframe:meta-libraries` (P9-12), which
    /// [`default_features`] leaves out: `libraries()` lists Movies, Shows
    /// and Music, each with the sources the person may see, rather than
    /// each source as a library.
    pub fn meta_libraries(mut self) -> Self {
        self.features.insert(Feature::MetaLibraries);
        self
    }
}

/// The regular features an app names unless it chooses its own
/// ([`ClientOptions::features`]): every one this SDK knows but
/// `spoolframe:meta-libraries`, which changes what `libraries()` lists,
/// so only an app drawn for it opts in ([`ClientOptions::meta_libraries`]).
pub fn default_features() -> Features {
    Features::all() - Feature::MetaLibraries
}

/// This device. Cheap to clone: every clone is the same device.
#[derive(Clone)]
pub struct Client {
    pub(crate) inner: Arc<Inner>,
}

/// The last clone is gone without [`Client::close`]: each link is closed
/// all the same, so its supervisor ends and lets the link, its connection
/// and the watches of its state go, rather than keep the server's
/// connection up for no one.
impl Drop for Inner {
    fn drop(&mut self) {
        for (_, link) in self.links.get_mut().drain() {
            link.close();
        }
        // Its downloads' tasks hold their own share of them, not the
        // client: told it is gone, they end, as at Client::close.
        self.downloads.client_gone();
    }
}

/// A [`Client`] that does not keep it open: for a watch that ends once
/// the app has dropped every clone ([`Client::downgrade`]).
#[derive(Clone)]
pub struct WeakClient(std::sync::Weak<Inner>);

impl WeakClient {
    /// The client, while any clone of it is held.
    pub fn upgrade(&self) -> Option<Client> {
        self.0.upgrade().map(|inner| Client { inner })
    }
}

impl Client {
    /// A handle to this client that does not keep it open.
    pub fn downgrade(&self) -> WeakClient {
        WeakClient(Arc::downgrade(&self.inner))
    }
}

/// Where a server is to be found, of what changes without a new link
/// ([`Client::dial_hints`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DialHints {
    pub(crate) heard: Option<Vec<SocketAddr>>,
    pub(crate) manual: Option<Vec<SocketAddr>>,
    pub(crate) relays: Option<Vec<String>>,
}

pub(crate) struct Inner {
    pub(crate) endpoint: Endpoint,
    pub(crate) storage: Arc<dyn Storage>,
    pub(crate) device: Device,
    pub(crate) timeouts: Timeouts,
    /// What every Hello asks for.
    pub(crate) experimental: crate::Experimental,
    /// The regular features named in each `Hello`.
    pub(crate) features: Features,
    /// The device's language, said in each `Hello`.
    pub(crate) language: Option<String>,
    /// Where each request's trace comes from.
    pub(crate) trace: Option<TraceSource>,
    pub(crate) discovery: Discovery,
    /// Addresses the app gave for servers, and invites' hints.
    pub(crate) manual: Mutex<HashMap<EndpointId, Vec<SocketAddr>>>,
    /// Invites' relays, for a server not saved yet.
    pub(crate) invite_relays: Mutex<HashMap<EndpointId, Vec<String>>>,
    /// Servers looked up at a typed address this run
    /// ([`Client::look_up_server`]): the origin, and the document's
    /// hints as an invite link with no code, which pinning saves.
    pub(crate) looked_up: Mutex<HashMap<EndpointId, (String, spoolframe_protocol::invite::Invite)>>,
    /// Whether `http://` addresses may be looked up: only a test's.
    pub(crate) http_lookups: std::sync::atomic::AtomicBool,
    /// What reads `_spoolframe` records in place of the endpoint's DNS
    /// resolver: only a test's ([`Client::look_up_domain`]).
    pub(crate) txt_lookup: Mutex<Option<Arc<dyn crate::TxtLookup>>>,
    /// Domains with no Spoolframe record lately.
    pub(crate) dns_misses: Mutex<crate::dns_discovery::Misses>,
    /// The plays holding each paired server's relays with a play token:
    /// its relays leave the relay map once none does.
    play_relays: Mutex<HashMap<EndpointId, usize>>,
    /// The paired servers this device did not reach itself in this run.
    pub(crate) unreached: crate::unreached::Unreached,
    /// The pkarr relays servers are looked up at.
    pub(crate) lookups: Mutex<std::collections::HashSet<String>>,
    /// Which servers are reached through relays: their choices, and
    /// the client's ([`Client::relays`]) for the rest.
    pub(crate) relay_policy: Arc<RelayPolicy>,
    /// What lookups answered and how dials went, for
    /// [`Client::reachability`].
    pub(crate) reach: Arc<ReachLog>,
    /// [`ClientOptions::lan_discovery`]: mDNS is one of the lookups.
    lan_discovery: bool,
    /// Each server's connection and its state.
    links: Mutex<HashMap<EndpointId, Arc<Link>>>,
    /// The tasks saving where each connection reached its server
    /// ([`save_reached`]): [`Client::close`] lets them finish, so an
    /// address reached just before the app closes is not lost.
    saves: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Serializes read-modify-write of the saved servers and sessions.
    pub(crate) saving: tokio::sync::Mutex<()>,
    /// What was last noted of each profile's user ([`Client::note_user`]),
    /// by server and username: noting the same again touches no storage.
    pub(crate) noted_users: parking_lot::Mutex<HashMap<(EndpointId, String), (bool, String)>>,
    /// Each user's newest token, by server and user id: what the catalog
    /// cache reads its entries again with, whichever session read them.
    pub(crate) newest_tokens: parking_lot::Mutex<HashMap<(EndpointId, String), SessionId>>,
    revisions: Mutex<HashMap<PlaybackKey, RevisionState>>,
    progress_sequences: Mutex<HashMap<PlaybackKey, RevisionState>>,
    activating: tokio::sync::Mutex<()>,
    /// The portable identities on this device, over the same storage.
    portable: Portable,
    /// A pairing code is shown: one at a time.
    pub(crate) pairing: Arc<std::sync::atomic::AtomicBool>,
    /// Refusals on this device, as logged.
    pub(crate) refusals: Arc<crate::refusals::Refusals>,
    /// Playbacks whose share of a server's uplink changed, as the
    /// servers told: each managed playback in Auto follows its own.
    pub(crate) shares: tokio::sync::broadcast::Sender<crate::PlaybackShare>,
    /// Playlist changes the servers told.
    pub(crate) playlist_events: tokio::sync::broadcast::Sender<crate::PlaylistEvent>,
    /// Subtitle timing changes the servers told.
    pub(crate) subtitle_events: tokio::sync::broadcast::Sender<crate::SubtitleTimingEvent>,
    /// Library changes the servers told.
    pub(crate) library_events: tokio::sync::broadcast::Sender<crate::LibrariesChanged>,
    /// Profile changes the servers told, or calls' answers said.
    pub(crate) profile_events: tokio::sync::broadcast::Sender<crate::ProfileEvent>,
    /// Watch state changes the servers told.
    pub(crate) watch_events: tokio::sync::broadcast::Sender<crate::WatchEvent>,
    /// This device's downloads and their manager.
    pub(crate) downloads: Arc<crate::downloads::Shared>,
    /// Catalog reads kept, with [`ClientOptions::catalog_cache`].
    pub(crate) catalog: Option<Arc<crate::catalog_cache::CatalogCache>>,
    /// The screen as the app said it is now ([`Client::set_display`]).
    display: Mutex<Option<spoolframe_types::DisplayCapabilities>>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("id", &self.id())
            .field("device", &self.inner.device.name)
            .finish_non_exhaustive()
    }
}

/// A play's hold on a paired server's relays with its play token
/// ([`Client::hold_play_token`]).
#[derive(Debug)]
pub(crate) struct PlayRelays {
    inner: std::sync::Weak<Inner>,
    id: EndpointId,
    urls: Vec<RelayUrl>,
}

impl Drop for PlayRelays {
    fn drop(&mut self) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        {
            let mut held = inner.play_relays.lock();
            let Some(count) = held.get_mut(&self.id) else {
                return;
            };
            *count -= 1;
            if *count > 0 {
                return;
            }
            held.remove(&self.id);
        }
        let urls = std::mem::take(&mut self.urls);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                for url in urls {
                    inner.endpoint.remove_relay(&url).await;
                }
            });
        }
    }
}

impl Client {
    /// Open this device: its key from `storage` (made on first start), and
    /// an endpoint that listens for servers on the LAN, never announces
    /// itself, and reaches a server through the relays it told.
    /// Requests wait for answers as [`Timeouts::default`] says.
    /// [`Client::open_with_options`] can turn the listening or the relays
    /// off.
    pub async fn open(storage: Arc<dyn Storage>, device: Device) -> Result<Self, SdkError> {
        Self::open_with(storage, device, Timeouts::default()).await
    }

    /// [`Client::open`], with requests waiting for answers as `timeouts`
    /// says.
    pub async fn open_with(
        storage: Arc<dyn Storage>,
        device: Device,
        timeouts: Timeouts,
    ) -> Result<Self, SdkError> {
        let options = ClientOptions {
            timeouts,
            ..ClientOptions::default()
        };
        Self::open_with_options(storage, device, options).await
    }

    /// [`Client::open`], as `options` say: its timeouts, and whether it
    /// listens for servers on the LAN.
    pub async fn open_with_options(
        storage: Arc<dyn Storage>,
        device: Device,
        options: ClientOptions,
    ) -> Result<Self, SdkError> {
        let ClientOptions {
            timeouts,
            lan_discovery,
            relays,
            experimental,
            features,
            downloads_dir,
            catalog_cache,
            language,
            trace,
        } = options;
        // Once, so a trace's reads can be told cached or not: the cache
        // is off by default, and an app may turn it on.
        tracing::trace!(
            target: "spoolframe_perf",
            catalog_cache = catalog_cache.as_ref().map_or(0, |c| c.capacity),
            meta_libraries = features.contains(Feature::MetaLibraries),
            lan_discovery,
            relays,
            traced = trace.is_some(),
            "sdk.options"
        );
        let relay_policy = Arc::new(RelayPolicy::new(relays));
        let reach = Arc::new(ReachLog::default());
        let key = load_or_create_key(storage.clone()).await?;
        // Minimal: no pkarr or DNS lookup, so a LAN client never tries the
        // Internet. mDNS only listens: a laptop or a TV must not announce
        // itself to the network.
        let cannot_bind =
            |e: String| SdkError::Unreachable(format!("cannot bind the endpoint: {e}"));
        let mdns = if lan_discovery {
            let mdns = MdnsAddressLookup::builder()
                .advertise(false)
                .service_name(lan::MDNS_SERVICE)
                .build(key.public())
                .map_err(|e| cannot_bind(e.to_string()))?;
            // Subscribed at once, before anything else awaits: the lookup
            // listens from `build`, and what it hears before a subscription
            // is never reported, nor are its repeats. A client subscribed
            // only after binding its endpoint, which a loaded host can take
            // over a second to do, never listed a server it heard meanwhile.
            let discovery = Discovery::start(&mdns).await;
            Some((mdns, discovery))
        } else {
            None
        };
        let transport = transport_config();
        // An empty map, relays on or off: no home relay of its own, and so
        // no relay contacted at start or ever probed. Iroh reaches any
        // relay a server is dialled through; the server's own list is
        // where it can be reached. Whether a server is dialled through
        // its relays is its own choice or the client's (`RelayPolicy`):
        // a disabled relay transport would make that choice for every
        // server, and an invite could not be redeemed through its relays
        // on a device with them off.
        let endpoint = Endpoint::builder(presets::Minimal)
            .secret_key(key)
            .relay_mode(RelayMode::Custom(RelayMap::empty()))
            .transport_config(transport)
            .bind()
            .await
            .map_err(|e| cannot_bind(e.to_string()))?;
        let discovery = match mdns {
            Some((mdns, discovery)) => {
                // The same lookup finds the addresses of servers being
                // dialled, and what it finds for a dial is heard too.
                endpoint
                    .address_lookup()
                    .map_err(|e| cannot_bind(e.to_string()))?
                    .add(RelayFiltered::new(
                        discovery.overhearing(mdns),
                        relay_policy.clone(),
                        MDNS_LOOKUP,
                        reach.clone(),
                    ));
                discovery
            }
            None => Discovery::off(),
        };
        let client = Self {
            inner: Arc::new(Inner {
                endpoint,
                storage: storage.clone(),
                device,
                timeouts,
                experimental,
                features,
                language,
                trace,
                discovery,
                manual: Mutex::default(),
                invite_relays: Mutex::default(),
                looked_up: Mutex::default(),
                http_lookups: std::sync::atomic::AtomicBool::new(false),
                txt_lookup: Mutex::default(),
                dns_misses: Mutex::default(),
                play_relays: Mutex::default(),
                unreached: crate::unreached::Unreached::default(),
                lookups: Mutex::default(),
                relay_policy,
                reach,
                lan_discovery,
                links: Mutex::default(),
                saves: Mutex::default(),
                saving: tokio::sync::Mutex::default(),
                noted_users: Default::default(),
                newest_tokens: Default::default(),
                revisions: Mutex::default(),
                progress_sequences: Mutex::default(),
                activating: tokio::sync::Mutex::default(),
                portable: Portable::new(storage.clone()),
                pairing: Arc::default(),
                refusals: Arc::default(),
                shares: tokio::sync::broadcast::channel(64).0,
                playlist_events: tokio::sync::broadcast::channel(64).0,
                subtitle_events: tokio::sync::broadcast::channel(64).0,
                library_events: tokio::sync::broadcast::channel(16).0,
                profile_events: tokio::sync::broadcast::channel(16).0,
                watch_events: tokio::sync::broadcast::channel(64).0,
                downloads: crate::downloads::Shared::open(downloads_dir).await,
                catalog: catalog_cache.map(|config| {
                    crate::catalog_cache::CatalogCache::new(
                        tokio::runtime::Handle::current(),
                        config,
                    )
                }),
                display: Mutex::default(),
            }),
        };
        // Where saved servers publish: looked up there from the
        // start; and each one's relay choice.
        for server in servers::load(client.inner.storage.as_ref()).await? {
            if let Some(url) = &server.lookup {
                client.look_up_at(url);
            }
            client.look_up_fallback(&server);
            if let Ok(id) = dial_id(&server.endpoint_id) {
                client.inner.relay_policy.choose(id, server.use_relays);
            }
        }
        client
            .inner
            .downloads
            .locks
            .load(client.inner.storage.clone())
            .await?;
        client.inner.downloads.start(Arc::downgrade(&client.inner));
        Ok(client)
    }

    /// The servers this device knows: saved ones and ones heard on the LAN,
    /// one entry per key. Saved first, then heard, each by name.
    ///
    /// A server heard under a saved server's name, with another key, while
    /// the saved key is not heard, is not listed apart: it is that server's
    /// entry, whose connect says [`SdkError::IdentityChanged`].
    pub async fn servers(&self) -> Result<Vec<ServerEntry>, SdkError> {
        let saved = servers::load(self.inner.storage.as_ref()).await?;
        let mut heard = self.inner.discovery.heard();
        let away = away(&saved, &heard);
        let mut entries: Vec<ServerEntry> = saved
            .into_iter()
            .map(|s| {
                let on_lan = dial_id(&s.endpoint_id)
                    .ok()
                    .and_then(|id| heard.remove(&id));
                self.saved_entry(s, on_lan)
            })
            .collect();
        let mut unsaved: Vec<ServerEntry> = heard
            .into_iter()
            .filter(|(_, h)| !away.contains(&h.name))
            .map(|(id, h)| heard_entry(id, h))
            .collect();
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        unsaved.sort_by(|a, b| a.name.cmp(&b.name));
        entries.extend(unsaved);
        Ok(entries)
    }

    /// Server `endpoint_id` as [`Client::servers`] lists it; `None` for
    /// one neither saved nor heard on the LAN.
    pub async fn server(&self, endpoint_id: &EndpointKey) -> Result<Option<ServerEntry>, SdkError> {
        let mut saved = servers::load(self.inner.storage.as_ref()).await?;
        let mut heard = self.inner.discovery.heard();
        let id = dial_id(endpoint_id).ok();
        let on_lan = id.and_then(|id| heard.remove(&id));
        if let Some(at) = saved.iter().position(|s| s.endpoint_id == *endpoint_id) {
            return Ok(Some(self.saved_entry(saved.swap_remove(at), on_lan)));
        }
        heard.extend(id.zip(on_lan.clone()));
        let away = away(&saved, &heard);
        Ok(id
            .zip(on_lan)
            .filter(|(_, h)| !away.contains(&h.name))
            .map(|(id, h)| heard_entry(id, h)))
    }

    /// The servers heard on the LAN now, saved or not, by name: as
    /// [`Client::lan_servers`], which lists the saved ones first.
    pub async fn servers_on_network(&self) -> Result<Vec<ServerEntry>, SdkError> {
        let mut servers = self.lan_servers().await?;
        servers.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(servers)
    }

    /// Saved server `s` as [`Client::servers`] lists it, heard on the LAN
    /// as `on_lan` if it is.
    fn saved_entry(&self, s: SavedServer, on_lan: Option<Heard>) -> ServerEntry {
        let id = dial_id(&s.endpoint_id).ok();
        let addrs = listed([
            id.map(|id| self.in_use(id)).unwrap_or_default(),
            on_lan.as_ref().map(|h| h.addrs.clone()).unwrap_or_default(),
            s.addrs(),
        ]);
        ServerEntry {
            fingerprint: s.endpoint_id.fingerprint(),
            pinned_at: s.pinned_at.map(servers::time),
            verified_at: s.verified_at.map(servers::time),
            last_connected_at: s.last_connected_at.map(servers::time),
            last_used_at: s.last_used_at_ms.map(servers::time_ms),
            server_id: s.pinned_id().cloned(),
            endpoint_id: s.endpoint_id,
            name: s.name,
            pinned: true,
            verified: s.verified,
            on_network: on_lan.is_some(),
            addrs,
            advertised_at: s.advertised_at.map(servers::time),
            advertised_addrs: s.advertised_addrs,
            relays: s.relays,
            relays_edited: s.relays_edited,
            user_addrs: s.user_addrs,
            use_relays: s.use_relays,
        }
    }

    /// Changes of [`Client::servers`]: a server heard or gone on the LAN, or
    /// one pinned or forgotten. The first answer comes before mDNS has had
    /// time to hear anything (about a second), so an app lists once, then
    /// again on every change.
    pub fn watch_servers(&self) -> ServersWatch {
        ServersWatch(self.inner.discovery.watch())
    }

    /// Every change of a playback's share of its server's uplink, from
    /// every server this device is connected to, as the server
    /// tells it: the handle and the most it may take now, bits/s. A
    /// managed playback in Auto plans itself again on its own; this is for
    /// showing it ([`crate::ManagedPlayback::share`] holds a playback's
    /// last). Changes before the call are not seen.
    pub fn playback_shares(&self) -> tokio::sync::broadcast::Receiver<crate::PlaybackShare> {
        self.inner.shares.subscribe()
    }

    /// Every playlist change a server this device is connected to tells
    /// it of: a playlist made, changed or gone, or the pins
    /// changed, for a user signed in there. Changes before the call, or
    /// while not connected, are not seen: read what is shown again on
    /// connecting.
    pub fn playlist_events(&self) -> tokio::sync::broadcast::Receiver<crate::PlaylistEvent> {
        self.inner.playlist_events.subscribe()
    }

    /// Every subtitle timing change a server this device is connected to
    /// tells it of: a track of an item this device asked the
    /// tracks of, or plays, synced, set back to its original timing, or
    /// offset, by anyone. A player showing the track reads it again.
    pub fn subtitle_timing_events(
        &self,
    ) -> tokio::sync::broadcast::Receiver<crate::SubtitleTimingEvent> {
        self.inner.subtitle_events.subscribe()
    }

    /// The watch state of `items` changed on server `server` (its key)
    /// other than through this client: another device marked them, or a
    /// server event said so. Kept reads of them, of the shows and seasons
    /// of those kept, and Home are forgotten, for every user of that
    /// server. Nothing with the cache off.
    pub fn watch_changed(&self, server: &EndpointKey, items: &[spoolframe_types::MediaId]) {
        if let Some(catalog) = &self.inner.catalog {
            catalog.watch_changed(&server.to_string(), items);
        }
    }

    /// Forget every kept catalog read, of every server: the next reads
    /// ask the servers.
    pub fn forget_catalog(&self) {
        if let Some(catalog) = &self.inner.catalog {
            catalog.clear_all();
        }
    }

    /// Every time a server this device is connected to says its libraries
    /// changed (experimental `federation`): a paired server came
    /// online or went offline, or shared or stopped sharing a library. A
    /// screen listing that server's libraries lists them again.
    pub fn libraries_events(&self) -> tokio::sync::broadcast::Receiver<crate::LibrariesChanged> {
        self.inner.library_events.subscribe()
    }

    /// Every change to a profile signed in on this device, on any
    /// server: the user removed from this device or their PIN changed, as
    /// a server tells it with `spoolframe:october-2026` on
    /// ([`crate::ClientOptions::features`] names it by default), and a
    /// session ended or a password to change, as a call's answer
    /// says. A "Who's watching" screen, and the profile shown, follow them.
    /// Changes before the call, or while not connected, are not seen.
    pub fn profile_events(&self) -> tokio::sync::broadcast::Receiver<crate::ProfileEvent> {
        self.inner.profile_events.subscribe()
    }

    /// Every change to a signed-in user's watch state made on another
    /// device, on any server, as a server tells it with
    /// `spoolframe:october-2026` on ([`crate::ClientOptions::features`]
    /// names it by default). This device's own changes are not told.
    /// Changes while not connected are not seen: read again on
    /// connecting.
    pub fn watch_events(&self) -> tokio::sync::broadcast::Receiver<crate::WatchEvent> {
        self.inner.watch_events.subscribe()
    }

    /// Where a paired server of server `home`'s may be dialled: its
    /// `addrs` and `relays` as its pair keeps them, for a dial that is not
    /// saved. What does not read is left out. Its relays are used as
    /// `home`'s are: a device that reaches its own server through relays
    /// reaches the paired one through its relays too.
    pub(crate) fn remember_paired_server(
        &self,
        home: EndpointId,
        id: EndpointId,
        addrs: &[String],
        relays: &[String],
    ) {
        let addrs: Vec<SocketAddr> = addrs.iter().filter_map(|a| a.parse().ok()).collect();
        self.inner.manual.lock().insert(id, addrs);
        self.inner.invite_relays.lock().insert(id, relays.to_vec());
        let relayed = self.inner.relay_policy.allows(&home);
        self.inner.relay_policy.choose(id, Some(relayed));
    }

    /// The relays server `id` is dialled through now: none with its relays
    /// off.
    pub(crate) fn relays_to(&self, id: EndpointId) -> Vec<RelayUrl> {
        self.relays_of(id, None)
    }

    /// Reach paired server `id`'s relays with `token`'s relay token:
    /// its relay lets this device through as the token's holder,
    /// and, once the token is redeemed, as long as the session it opened
    /// lives. In the endpoint's relay map, as an invite's token is
    /// ([`crate::invites`]), for as long as the hold lives: dropped, by
    /// the play's end or its start failing, and no other play holding
    /// them, they leave it, so a later connection to them never presents a
    /// token that is used up. None when `id` is not reached through
    /// relays.
    pub(crate) async fn hold_play_token(
        &self,
        id: EndpointId,
        token: &FederationToken,
    ) -> Option<PlayRelays> {
        use spoolframe_protocol::relay_access::play_relay_token;
        let urls = self.relays_of(id, None);
        if urls.is_empty() {
            return None;
        }
        let relay_token = play_relay_token(
            token,
            &spoolframe_protocol::EndpointKey::from_bytes(*self.inner.endpoint.id().as_bytes()),
        );
        *self.inner.play_relays.lock().entry(id).or_default() += 1;
        for url in &urls {
            let config =
                iroh::RelayConfig::new(url.clone(), None).with_auth_token(relay_token.clone());
            self.inner
                .endpoint
                .insert_relay(url.clone(), std::sync::Arc::new(config))
                .await;
        }
        Some(PlayRelays {
            inner: Arc::downgrade(&self.inner),
            id,
            urls,
        })
    }

    /// Where to find server `endpoint_id`, from outside the LAN's records:
    /// typed in, or from an invite. A hint like any other: the key is
    /// still proven on connect.
    pub fn add_address(
        &self,
        endpoint_id: &EndpointKey,
        addrs: Vec<SocketAddr>,
    ) -> Result<(), SdkError> {
        let id = dial_id(endpoint_id)?;
        self.inner.manual.lock().insert(id, addrs);
        // Somewhere new to try: the next call dials, though the last dial
        // failed a moment ago.
        if let Some(link) = self.inner.links.lock().get(&id) {
            link.dial_now();
        }
        Ok(())
    }

    /// Connect to server `endpoint_id`, or use the open connection, and say
    /// who answered: its name and its key's fingerprint. A server not saved
    /// yet must have been heard on the LAN or given an address, and is not
    /// saved by this: the app shows the fingerprint, then calls
    /// [`Client::pin`]. Until then only `Hello` is sent to it.
    ///
    /// The pin is the pair of the key and the server id: a saved
    /// server connects only when both answer as pinned, and the name it
    /// answers with is saved, whatever it is.
    ///
    /// [`SdkError::IdentityChanged`] when a saved server seems to answer
    /// with another key: `endpoint_id` answers with a saved
    /// server's server id. For a saved server with no server id pinned
    /// yet, also when `endpoint_id` is heard under its name while its own key
    /// is not, or when it cannot be reached and another key is heard
    /// under its name. Nothing is saved; [`Client::trust_new_identity`]
    /// replaces the pin if the user says so.
    ///
    /// [`SdkError::ServerIdChanged`] when a saved server answers under its
    /// key with another server id: refused, and nothing is saved. A key
    /// and a server id that are both new are another server: nothing
    /// pinned applies to it.
    pub async fn connect(&self, endpoint_id: &EndpointKey) -> Result<ServerEntry, SdkError> {
        let id = dial_id(endpoint_id)?;
        let saved = servers::load(self.inner.storage.as_ref()).await?;
        let pinned = saved
            .iter()
            .find(|s| s.endpoint_id == *endpoint_id)
            .cloned();
        if pinned.is_none()
            && let Some(old) = self.replaced_by(&saved, id)
        {
            return Err(SdkError::IdentityChanged {
                saved: old.endpoint_id,
                now: *endpoint_id,
                server_id: old.pinned_id().cloned(),
            });
        }
        let conn = match self.link(id).connection(self).await {
            Ok(conn) => conn,
            Err(e) => {
                if let Some(old) = &pinned
                    && let Some(now) = self.replacement(old)
                {
                    return Err(SdkError::IdentityChanged {
                        saved: old.endpoint_id,
                        now: endpoint_key(&now),
                        server_id: old.pinned_id().cloned(),
                    });
                }
                return Err(e);
            }
        };
        if pinned.is_none()
            && let Some(old) = same_server(&saved, id, &conn.info.server_id)
        {
            return Err(SdkError::IdentityChanged {
                saved: old.endpoint_id,
                now: *endpoint_id,
                server_id: old.pinned_id().cloned(),
            });
        }
        // Read again: dialling it has just dated the connect.
        let pinned = servers::load(self.inner.storage.as_ref())
            .await?
            .into_iter()
            .find(|s| s.endpoint_id == *endpoint_id);
        Ok(self.entry(id, &conn, pinned.as_ref()))
    }

    /// Save server `endpoint_id`, which [`Client::connect`] reached, with
    /// `verified` saying whether the user confirmed its fingerprint.
    /// A saved server keeps its pin and only has `verified` set: "Verify
    /// now", with no reconnect.
    pub async fn pin(
        &self,
        endpoint_id: &EndpointKey,
        verified: bool,
    ) -> Result<ServerEntry, SdkError> {
        let id = dial_id(endpoint_id)?;
        {
            let storage = self.inner.storage.as_ref();
            let _saving = self.inner.saving.lock().await;
            let mut saved = servers::load(storage).await?;
            if let Some(server) = saved.iter_mut().find(|s| s.endpoint_id == *endpoint_id) {
                server.set_verified(verified);
                self.apply_looked_up(id, server);
                let entry = self.saved_entry(server.clone(), self.inner.discovery.get(&id));
                servers::save(storage, &saved).await?;
                self.inner.discovery.changed();
                return Ok(entry);
            }
            // A pin is never taken over this way: that is
            // `trust_new_identity`, which the user has to choose.
            if let Some(old) = self.replaced_by(&saved, id) {
                return Err(SdkError::IdentityChanged {
                    saved: old.endpoint_id,
                    now: *endpoint_id,
                    server_id: old.pinned_id().cloned(),
                });
            }
        }
        let conn = self.link(id).connection(self).await?;
        let storage = self.inner.storage.as_ref();
        let _saving = self.inner.saving.lock().await;
        // Read under the lock: an address the connection reaches from now
        // on is saved by `save_reached`, which waits for it.
        let mut server = SavedServer::pinned_now(
            conn.info.name.clone(),
            endpoint_id.to_owned(),
            conn.info.server_id.clone(),
            conn.reached(),
            verified,
        );
        server.connected_over(conn.selected_addr());
        self.apply_looked_up(id, &mut server);
        let mut saved = servers::load(storage).await?;
        // Nor this way, by a new key that says it is a saved server.
        if let Some(old) = same_server(&saved, id, &conn.info.server_id) {
            return Err(SdkError::IdentityChanged {
                saved: old.endpoint_id,
                now: *endpoint_id,
                server_id: old.pinned_id().cloned(),
            });
        }
        saved.retain(|s| s.endpoint_id != *endpoint_id);
        tracing::info!(
            id = %endpoint_id,
            name = server.name,
            verified,
            "pinned a new server"
        );
        saved.push(server.clone());
        servers::save(storage, &saved).await?;
        self.inner.discovery.changed();
        Ok(self.entry(id, &conn, Some(&server)))
    }

    /// Replace saved server `saved_id`'s pin with `new_id`, which answered in
    /// its place, after the user checked `new_id`'s fingerprint.
    /// The old key's sessions are forgotten: they belonged to the server
    /// that key was, so everyone signs in again.
    ///
    /// The new pin is `new_id` with the server id it answers with. When
    /// the server only replaced its key, that is the id pinned before,
    /// so its app passkeys, made for that id, still sign in: the
    /// SDK makes their challenges with the new key from now on.
    pub async fn trust_new_identity(
        &self,
        saved_id: &EndpointKey,
        new_id: &EndpointKey,
    ) -> Result<ServerEntry, SdkError> {
        let old = dial_id(saved_id)?;
        let new = dial_id(new_id)?;
        let conn = self.link(new).connection(self).await?;
        if let Some(link) = self.inner.links.lock().remove(&old) {
            link.close();
        }
        let storage = self.inner.storage.as_ref();
        let _saving = self.inner.saving.lock().await;
        // The user checked the new key's fingerprint to get here.
        let mut server = SavedServer::pinned_now(
            conn.info.name.clone(),
            new_id.to_owned(),
            conn.info.server_id.clone(),
            conn.reached(),
            true,
        );
        server.connected_over(conn.selected_addr());
        let mut saved = servers::load(storage).await?;
        let Some(at) = saved.iter().position(|s| s.endpoint_id == *saved_id) else {
            return Err(SdkError::UnknownServer(saved_id.to_owned().to_string()));
        };
        // Still the server looked up there, now under its new key; and a
        // lookup's hints for the new key, as pinning saves them.
        server.looked_up_at = saved[at].looked_up_at.clone();
        server.user_addrs = saved[at].user_addrs.clone();
        self.apply_looked_up(new, &mut server);
        tracing::warn!(
            old = %saved_id,
            new = %new_id,
            "replaced a server's pin, as the user asked"
        );
        // Sessions first: stopping between the two writes leaves the old
        // pin with no sessions, never tokens under a pin no longer saved.
        storage
            .set_secret(&keys::sessions(&saved_id.to_string()), None)
            .await?;
        saved[at] = server.clone();
        servers::save(storage, &saved).await?;
        self.inner.discovery.changed();
        Ok(self.entry(new, &conn, Some(&server)))
    }

    /// A saved server with no server id pinned yet that `id` answers in
    /// place of: `id` is heard under its name, and its own key is not
    /// heard. One with an id is matched by it ([`same_server`]).
    fn replaced_by<'a>(&self, saved: &'a [SavedServer], id: EndpointId) -> Option<&'a SavedServer> {
        let heard = self.inner.discovery.get(&id)?;
        saved.iter().find(|s| {
            s.server_id.is_none()
                && s.name == heard.name
                && s.endpoint_id != endpoint_key(&id)
                && dial_id(&s.endpoint_id)
                    .map_or(true, |own| self.inner.discovery.get(&own).is_none())
        })
    }

    /// Another key heard under saved server `server`'s name while its own is
    /// not heard, if `server` has no server id pinned yet: a name says
    /// nothing about one that has.
    fn replacement(&self, server: &SavedServer) -> Option<EndpointId> {
        if server.server_id.is_some() {
            return None;
        }
        let heard = self.inner.discovery.heard();
        if dial_id(&server.endpoint_id).is_ok_and(|own| heard.contains_key(&own)) {
            return None;
        }
        heard
            .into_iter()
            .find(|(id, h)| h.name == server.name && endpoint_key(id) != server.endpoint_id)
            .map(|(id, _)| id)
    }

    /// `id` as `conn` reached it, saved as `saved` says.
    pub(crate) fn entry(
        &self,
        id: EndpointId,
        conn: &ServerConnection,
        saved: Option<&SavedServer>,
    ) -> ServerEntry {
        ServerEntry {
            endpoint_id: endpoint_key(&id),
            name: conn.info.name.clone(),
            addrs: listed([
                conn.remote_addrs(),
                conn.reached(),
                saved.map(SavedServer::addrs).unwrap_or_default(),
            ]),
            fingerprint: fingerprint::fingerprint(id.as_bytes()),
            pinned: saved.is_some(),
            verified: saved.is_some_and(|s| s.verified),
            on_network: self.inner.discovery.get(&id).is_some(),
            pinned_at: saved.and_then(|s| s.pinned_at.map(servers::time)),
            verified_at: saved.and_then(|s| s.verified_at.map(servers::time)),
            last_connected_at: saved.and_then(|s| s.last_connected_at.map(servers::time)),
            last_used_at: saved.and_then(|s| s.last_used_at_ms.map(servers::time_ms)),
            server_id: Some(conn.info.server_id.clone()),
            advertised_addrs: saved
                .map(|s| s.advertised_addrs.clone())
                .unwrap_or_default(),
            relays: saved.map(|s| s.relays.clone()).unwrap_or_default(),
            advertised_at: saved.and_then(|s| s.advertised_at.map(servers::time)),
            use_relays: saved.and_then(|s| s.use_relays),
            relays_edited: saved.is_some_and(|s| s.relays_edited),
            user_addrs: saved.map(|s| s.user_addrs.clone()).unwrap_or_default(),
        }
    }

    /// What server `id` said in its latest Hello on this run, if it was
    /// reached. Never dials.
    pub(crate) fn hello(&self, id: EndpointId) -> Option<spoolframe_protocol::ServerInfo> {
        let link = self.inner.links.lock().get(&id).cloned();
        link.and_then(|l| l.info())
    }

    /// Where the open connection to `id` reaches it, the path in use
    /// first; nothing without one. Never dials.
    fn in_use(&self, id: EndpointId) -> Vec<SocketAddr> {
        let link = self.inner.links.lock().get(&id).cloned();
        link.and_then(|l| l.open())
            .map(|conn| conn.remote_addrs())
            .unwrap_or_default()
    }

    /// The server id pinned with saved server `id`'s key, which
    /// names its app passkeys' relying party. Every connection to a saved
    /// server pins it, or refuses one that differs, so after a call to it
    /// there is one.
    pub(crate) async fn pinned_server_id(&self, id: EndpointId) -> Result<ServerId, SdkError> {
        let saved = servers::load(self.inner.storage.as_ref()).await?;
        let server_id = saved
            .into_iter()
            .find(|s| s.endpoint_id == endpoint_key(&id))
            .and_then(|s| s.pinned_id().cloned())
            .ok_or_else(|| SdkError::NotPinned(id.to_string()))?;
        Ok(server_id)
    }

    /// Requests other than `Hello` go only to a pinned server.
    pub(crate) async fn require_pinned(&self, id: EndpointId) -> Result<(), SdkError> {
        let saved = servers::load(self.inner.storage.as_ref()).await?;
        if saved.iter().any(|s| s.endpoint_id == endpoint_key(&id)) {
            Ok(())
        } else {
            Err(SdkError::NotPinned(id.to_string()))
        }
    }

    /// Forget server `endpoint_id`: its pin and every session on it.
    pub async fn forget(&self, endpoint_id: &EndpointKey) -> Result<(), SdkError> {
        let id = dial_id(endpoint_id)?;
        // Closed before waiting for `saving`: no reconnect meanwhile.
        if let Some(link) = self.inner.links.lock().remove(&id) {
            link.close();
        }
        let _saving = self.inner.saving.lock().await;
        self.forget_saved(id).await?;
        self.inner
            .downloads
            .forget_playlists(&endpoint_id.to_string(), None)
            .await;
        Ok(())
    }

    /// The user of session `token`, `username`, left server `server`:
    /// take their profile off this device, and forget the server
    /// as [`Client::forget`] does once no other profile is kept for it.
    /// One step under `saving`, so a sign-in meanwhile is either kept, and
    /// the server with it, or comes after and finds it forgotten.
    pub(crate) async fn left(
        &self,
        server: EndpointId,
        token: &SessionId,
        username: &str,
    ) -> Result<(), SdkError> {
        let storage = self.inner.storage.as_ref();
        let _saving = self.inner.saving.lock().await;
        let mut stored = session::load(storage, &server).await?;
        stored.retain(|s| s.token.as_ref() != Some(token) && s.username != username);
        self.inner
            .downloads
            .forget_playlists(&server.to_string(), Some(username))
            .await;
        if stored.is_empty() {
            return self.forget_saved(server).await;
        }
        session::save(storage, &server, &stored).await?;
        Ok(())
    }

    /// Forget server `id`, its link, pin and sessions; the caller holds
    /// `saving`.
    async fn forget_saved(&self, id: EndpointId) -> Result<(), SdkError> {
        let key = endpoint_key(&id);
        let endpoint_id = key.to_string();
        let endpoint_id = endpoint_id.as_str();
        if let Some(link) = self.inner.links.lock().remove(&id) {
            link.close();
        }
        let storage = self.inner.storage.as_ref();
        // Sessions first: stopping between the two writes leaves a pinned
        // server with no sessions, never tokens for a server not saved.
        storage
            .set_secret(&keys::sessions(endpoint_id), None)
            .await?;
        let mut saved = servers::load(storage).await?;
        saved.retain(|s| s.endpoint_id != key);
        servers::save(storage, &saved).await?;
        self.inner.relay_policy.choose(id, None);
        self.inner.discovery.changed();
        Ok(())
    }

    /// Whether saved server `endpoint_id` is reached through relays: `Some`
    /// whatever the client's says, `None` as it says ([`Client::relays`]).
    /// Saved with the server, and used from the next connection: an open one is
    /// closed, and the next request dials again. [`SdkError::NotPinned`]
    /// for a server not saved.
    ///
    /// Off, the server is dialled at its addresses only, and an address
    /// lookup's record of it loses its relays. A path iroh opened through
    /// a relay earlier in this run may still be known to it; nothing
    /// dials a new one.
    pub async fn set_server_relays(
        &self,
        endpoint_id: &EndpointKey,
        relays: Option<bool>,
    ) -> Result<(), SdkError> {
        let id = dial_id(endpoint_id)?;
        {
            let storage = self.inner.storage.as_ref();
            let _saving = self.inner.saving.lock().await;
            let mut saved = servers::load(storage).await?;
            let Some(server) = saved.iter_mut().find(|s| s.endpoint_id == *endpoint_id) else {
                return Err(SdkError::NotPinned(endpoint_id.to_owned().to_string()));
            };
            if server.use_relays == relays {
                return Ok(());
            }
            server.use_relays = relays;
            servers::save(storage, &saved).await?;
        }
        self.inner.relay_policy.choose(id, relays);
        self.relays_changed(|server| *server == id).await
    }

    /// Whether servers with no choice of their own
    /// ([`Client::set_server_relays`]) are reached through relays:
    /// [`ClientOptions::relays`], or what [`Client::set_relays`] set since.
    pub fn relays(&self) -> bool {
        self.inner.relay_policy.default()
    }

    /// The device's relay switch from now on: every server with no choice
    /// of its own ([`Client::set_server_relays`] `None`) follows it at
    /// once, as that setter's server does: its open connection is
    /// closed, and the next request dials again. A server with a choice
    /// keeps it and its connection. Not saved: the app keeps the switch
    /// and passes it as [`ClientOptions::relays`] at the next open.
    pub async fn set_relays(&self, relays: bool) -> Result<(), SdkError> {
        let policy = &self.inner.relay_policy;
        if !policy.set_default(relays) {
            return Ok(());
        }
        self.relays_changed(|server| policy.follows_default(server))
            .await
    }

    /// After a relay choice changed for the servers `affected` names: each
    /// one's open connection closes, so the next request dials with the
    /// new choice; a saved server with relays on now and no relay or
    /// lookup known is looked up at n0's, as at open; and the server list
    /// is told.
    async fn relays_changed(&self, affected: impl Fn(&EndpointId) -> bool) -> Result<(), SdkError> {
        // Taken out under the lock, closed after it is let go.
        let closed: Vec<Arc<Link>> = self
            .inner
            .links
            .lock()
            .extract_if(|id, _| affected(id))
            .map(|(_, link)| link)
            .collect();
        for link in closed {
            link.close();
        }
        for server in servers::load(self.inner.storage.as_ref()).await? {
            self.look_up_fallback(&server);
        }
        self.inner.discovery.changed();
        Ok(())
    }

    /// Saved server `endpoint_id`'s relays from now on: those it is
    /// dialled through while its relays are on. Empty gives the list back
    /// to the server (its next `ServerAddresses` event, and an invite's
    /// link, fill it); otherwise it is the user's, and neither changes it.
    /// Used from the next connection: an open one is closed.
    /// [`SdkError::InvalidInput`] for one that is not an http(s) URL;
    /// [`SdkError::NotPinned`] for a server not saved. At most
    /// [`spoolframe_protocol::invite::MAX_HINTS`] are kept.
    pub async fn set_server_relay_urls(
        &self,
        endpoint_id: &EndpointKey,
        relays: Vec<String>,
    ) -> Result<(), SdkError> {
        let id = dial_id(endpoint_id)?;
        {
            let storage = self.inner.storage.as_ref();
            let _saving = self.inner.saving.lock().await;
            let mut saved = servers::load(storage).await?;
            let Some(server) = saved.iter_mut().find(|s| s.endpoint_id == *endpoint_id) else {
                return Err(SdkError::NotPinned(endpoint_id.to_owned().to_string()));
            };
            if !server.edit_relays(relays) {
                return Err(SdkError::InvalidInput(
                    "a relay is an http:// or https:// URL".into(),
                ));
            }
            self.look_up_fallback(server);
            servers::save(storage, &saved).await?;
        }
        if let Some(link) = self.inner.links.lock().remove(&id) {
            link.close();
        }
        self.inner.discovery.changed();
        Ok(())
    }

    /// Saved server `endpoint_id`'s own addresses from now on: where the
    /// user knows it is (a port forward, a fixed public IP), kept with it
    /// and dialled beside what the server tells, which never replaces
    /// them. Empty clears them. Each once, at most
    /// [`spoolframe_protocol::invite::MAX_HINTS`]. Used from the next
    /// connection: an open one is closed. [`SdkError::NotPinned`] for a
    /// server not saved.
    pub async fn set_server_addresses(
        &self,
        endpoint_id: &EndpointKey,
        addrs: Vec<SocketAddr>,
    ) -> Result<(), SdkError> {
        let id = dial_id(endpoint_id)?;
        {
            let storage = self.inner.storage.as_ref();
            let _saving = self.inner.saving.lock().await;
            let mut saved = servers::load(storage).await?;
            let Some(server) = saved.iter_mut().find(|s| s.endpoint_id == *endpoint_id) else {
                return Err(SdkError::NotPinned(endpoint_id.to_owned().to_string()));
            };
            let addrs = newest_first(&addrs, &[], spoolframe_protocol::invite::MAX_HINTS);
            if server.user_addrs == addrs {
                return Ok(());
            }
            server.user_addrs = addrs;
            servers::save(storage, &saved).await?;
        }
        if let Some(link) = self.inner.links.lock().remove(&id) {
            link.close();
        }
        self.inner.discovery.changed();
        Ok(())
    }

    /// Sign `username` in on server `endpoint_id` with a password, and
    /// keep the session. A one-time password an admin reset to gives a
    /// session whose [`Session::password_change_required`] is true: show
    /// "Choose a new password" and call [`Session::change_password`] with
    /// the one-time password as the current one. Until then every other
    /// request of the session's is [`SdkError::PasswordChangeRequired`].
    ///
    /// With `remember` ("Remember this device", never ticked by default),
    /// the server trusts this device for them: once the session ends,
    /// [`Client::resume_profile`] opens it again without a password, until
    /// they sign out here.
    pub async fn sign_in(
        &self,
        endpoint_id: &EndpointKey,
        username: &str,
        password: &str,
        remember: bool,
    ) -> Result<Session, SdkError> {
        let server = dial_id(endpoint_id)?;
        self.require_pinned(server).await?;
        let login = Request::LoginPassword(LoginPassword {
            username: username.to_owned(),
            password: password.to_owned(),
            remember,
        });
        let (token, remembered, password_change_required) =
            match self.call(server, None, login).await? {
                Reply::LoggedIn {
                    session,
                    remembered,
                    password_change_required,
                    ..
                } => (session, remembered, password_change_required),
                other => {
                    return Err(SdkError::Protocol(format!(
                        "login answered {}",
                        other.name()
                    )));
                }
            };
        let session = self
            .keep_session(server, token, Some(SignInMethod::Password), remembered)
            .await?;
        session.password_change_required.store(
            password_change_required,
            std::sync::atomic::Ordering::Relaxed,
        );
        Ok(session)
    }

    /// The users this device is trusted for on server `endpoint_id`,
    /// by username: for "Who's watching" once their sessions have
    /// ended. One with `auto_login` is the profile to open at start.
    /// Trust that lapsed or was removed is not listed.
    pub async fn trusted_profiles(
        &self,
        endpoint_id: &EndpointKey,
    ) -> Result<Vec<TrustedProfile>, SdkError> {
        let server = dial_id(endpoint_id)?;
        self.require_pinned(server).await?;
        let asked = self.inner.downloads.locks.asking();
        match self.call(server, None, Request::TrustedProfiles).await? {
            Reply::TrustedProfiles { profiles } => {
                // Whether each asks for their PIN here: what locks them
                // offline, unless one was required here since it was
                // asked.
                for p in &profiles {
                    self.inner.downloads.locks.seen_as_of(
                        asked,
                        &endpoint_key(&server),
                        &p.user_id,
                        p.pin_required,
                    );
                }
                Ok(profiles)
            }
            other => Err(SdkError::Protocol(format!(
                "TrustedProfiles answered {}",
                other.name()
            ))),
        }
    }

    /// Open a session for `user_id` (a [`TrustedProfile::user_id`]) on
    /// server `endpoint_id` without a password, on a device trusted for
    /// them, and keep it as a sign-in does. Its profile may start
    /// locked, as after any sign-in, when the device asks for their PIN.
    /// [`SdkError::SignInRequired`], whatever the reason, when the device
    /// is no longer trusted for them (removed, lapsed, or the user
    /// disabled): they sign in again in full.
    pub async fn resume_profile(
        &self,
        endpoint_id: &EndpointKey,
        user_id: &UserId,
    ) -> Result<Session, SdkError> {
        let server = dial_id(endpoint_id)?;
        self.require_pinned(server).await?;
        let resume = Request::ResumeProfile {
            user_id: user_id.to_owned(),
        };
        let (token, remembered) = match self.call(server, None, resume).await? {
            Reply::LoggedIn {
                session,
                remembered,
                ..
            } => (session, remembered),
            other => {
                return Err(SdkError::Protocol(format!(
                    "ResumeProfile answered {}",
                    other.name()
                )));
            }
        };
        // Not a sign-in: how they last signed in stays what it was.
        self.keep_session(server, token, None, remembered).await
    }

    /// Begin signing in on server `endpoint_id` with a passkey made in the
    /// app: what the platform's passkey API signs, for the relying
    /// party in [`PasskeyRequest::rp_id`], from [`PasskeyRequest::origin`]
    /// where the platform takes one. That is the server's own,
    /// `<server id>.spoolframe.app`, from the server id pinned with its key:
    /// pass it to the platform as it is, never a fixed one. No
    /// passkeys are listed: the platform offers whichever it has for this
    /// relying party, which are only this server's. With `username`, only
    /// that user's finish it. The challenge is this device's, for 5
    /// minutes; beginning again replaces it.
    ///
    /// The server sends a nonce; the challenge is
    /// [`spoolframe_protocol::app_passkey_challenge`] of `endpoint_id`, the
    /// pinned server dialled, and that nonce. A server that claims
    /// another's server id and hands on its nonce gets a signature the
    /// other refuses.
    pub async fn begin_passkey_sign_in(
        &self,
        endpoint_id: &EndpointKey,
        username: Option<&str>,
    ) -> Result<PasskeyRequest, SdkError> {
        let server = dial_id(endpoint_id)?;
        self.require_pinned(server).await?;
        let begin = Request::BeginPasskeySignIn {
            username: username.map(str::to_owned),
        };
        match self.call(server, None, begin).await? {
            Reply::PasskeySignInBegun(begun) => {
                let server_id = self.pinned_server_id(server).await?;
                Ok(begun.for_server(
                    &spoolframe_protocol::EndpointKey::from_bytes(*server.as_bytes()),
                    &server_id,
                ))
            }
            other => Err(SdkError::Protocol(format!(
                "BeginPasskeySignIn answered {}",
                other.name()
            ))),
        }
    }

    /// Finish it with what the passkey signed, and keep the session, as
    /// [`Client::sign_in`] does. A passkey that does not sign in (another
    /// server's, a removed one, an expired or spent challenge) is
    /// [`SdkError::InvalidCredentials`], counted as a failed sign-in (then
    /// [`SdkError::RateLimited`]).
    /// `remember` is as for [`Client::sign_in`].
    ///
    /// `signed.user_handle` is `None` when the platform gave no user
    /// handle; an empty one is sent as `None` too, which the server takes
    /// (it refuses empty bytes).
    pub async fn finish_passkey_sign_in(
        &self,
        endpoint_id: &EndpointKey,
        signed: FinishPasskeySignIn,
        remember: bool,
    ) -> Result<Session, SdkError> {
        let server = dial_id(endpoint_id)?;
        self.require_pinned(server).await?;
        let signed = without_empty_user_handle(signed);
        let (token, remembered) = match self
            .call(
                server,
                None,
                Request::FinishPasskeySignIn { signed, remember },
            )
            .await?
        {
            Reply::LoggedIn {
                session,
                remembered,
                ..
            } => (session, remembered),
            other => {
                return Err(SdkError::Protocol(format!(
                    "FinishPasskeySignIn answered {}",
                    other.name()
                )));
            }
        };
        self.keep_session(server, token, Some(SignInMethod::Passkey), remembered)
            .await
    }

    /// Ask server `endpoint_id` to sign this device in by someone approving
    /// it on another device they are signed in on: show the code
    /// and a QR code of the link, then [`Client::await_device_sign_in`].
    /// For a device without a keyboard (a TV).
    ///
    /// `remember` asks for this device to be trusted, as
    /// [`Client::sign_in`]'s does; the approver sees the request and
    /// decides.
    pub async fn begin_device_sign_in(
        &self,
        endpoint_id: &EndpointKey,
        remember: bool,
    ) -> Result<DeviceSignIn, SdkError> {
        let server = dial_id(endpoint_id)?;
        self.require_pinned(server).await?;
        match self
            .call(server, None, Request::BeginDeviceSignIn { remember })
            .await?
        {
            Reply::DeviceSignInStarted {
                request,
                code,
                expires_in_ms,
                web_url,
            } => Ok(DeviceSignIn {
                web_url: web_page(web_url),
                server: endpoint_key(&server),
                link: device_sign_in::link(&endpoint_key(&server), &code),
                display_code: device_sign_in::display(&code),
                code,
                request,
                expires_in: Duration::from_millis(expires_in_ms),
                remember,
            }),
            other => Err(SdkError::Protocol(format!(
                "BeginDeviceSignIn answered {}",
                other.name()
            ))),
        }
    }

    /// Wait until `sign_in` is approved, and keep the session it brings:
    /// [`SdkError::SignInDenied`] if it was refused, [`SdkError::SignInExpired`]
    /// once it is over (begin another). Drop the future to stop waiting.
    ///
    /// A connection that dies while waiting is replaced, and each round
    /// is asked again on the new one with the same operation id, for up
    /// to [`ROUND_RETRY`] in all. A round the server already answered is
    /// not run again: it replays the `LoggedIn` it sent, so an approval
    /// sent on a dead connection still brings its session. A server
    /// restarted meanwhile refuses the operation instead.
    /// [`SdkError::TimedOut`] or [`SdkError::Unreachable`] when no
    /// connection answers in that time: call this again with the same
    /// `sign_in`, which lives on the server until it expires.
    pub async fn await_device_sign_in(&self, sign_in: &DeviceSignIn) -> Result<Session, SdkError> {
        let server = dial_id(&sign_in.server)?;
        let until = tokio::time::Instant::now() + ROUND_RETRY;
        self.await_device_request_until(server, &sign_in.request, Some(until))
            .await
    }

    /// [`Client::await_device_sign_in`] until `cancelled` turns true:
    /// `Ok(None)` then, with nothing kept on this device. A wait for the
    /// next round stops at once. Once a round brings the approval, its
    /// session is kept whole, never cut off midway, and then, if
    /// cancelled meanwhile (or this future was dropped), signed out here
    /// and on the server, if it can be reached. For an app whose own
    /// cancellation does not drop the future (Swift).
    pub async fn await_device_sign_in_unless(
        &self,
        sign_in: &DeviceSignIn,
        mut cancelled: tokio::sync::watch::Receiver<bool>,
    ) -> Result<Option<Session>, SdkError> {
        let server = dial_id(&sign_in.server)?;
        let until = tokio::time::Instant::now() + ROUND_RETRY;
        let approved = tokio::select! {
            biased;
            _ = cancelled.wait_for(|c| *c) => return Ok(None),
            approved = self.await_device_approval(server, &sign_in.request, Some(until)) => approved?,
        };
        let (token, remembered) = approved;
        // Kept in a task of its own: the storage write is never cut off
        // midway, and a session kept as this future is dropped is
        // signed out after it ([`Unclaimed`]).
        let client = self.clone();
        let mut keeping = Unclaimed(Some(tokio::spawn(async move {
            client
                .keep_session(server, token, Some(SignInMethod::Device), remembered)
                .await
        })));
        let kept = keeping.take().await;
        let session = match kept {
            Ok(kept) => kept?,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(e) => return Err(SdkError::Unavailable(e.to_string())),
        };
        if *cancelled.borrow() {
            // Its own task too: dropped now, the sign-out still ends.
            let signing_out = tokio::spawn(session.discard());
            let _ = signing_out.await;
            return Ok(None);
        }
        Ok(Some(session))
    }

    /// The approval of device sign-in `request` on `server`: the session's
    /// token, and whether the device was remembered. Not kept.
    async fn await_device_approval(
        &self,
        server: EndpointId,
        request: &str,
        retry_until: Option<tokio::time::Instant>,
    ) -> Result<(SessionId, bool), SdkError> {
        loop {
            // Each round goes on the connection there is then: it may
            // have been replaced since, and the request lives on the server.
            let request = Request::AwaitDeviceSignIn {
                request: request.to_owned(),
            };
            match self.call_until(server, None, request, retry_until).await? {
                Reply::LoggedIn {
                    session,
                    remembered,
                    ..
                } => return Ok((session, remembered)),
                Reply::DeviceSignInPending => {}
                other => {
                    return Err(SdkError::Protocol(format!(
                        "AwaitDeviceSignIn answered {}",
                        other.name()
                    )));
                }
            }
        }
    }

    /// [`Client::await_device_sign_in`] of device sign-in `request` on
    /// `server`, whether this device began it or a phone offered it
    /// ([`crate::phone_sign_in`]): each round asked again as the same
    /// operation on every new connection until `retry_until`
    /// ([`Client::call_until`]), so a round the server answered on a
    /// connection that was cut is replayed and its session collected.
    pub(crate) async fn await_device_request_until(
        &self,
        server: EndpointId,
        request: &str,
        retry_until: Option<tokio::time::Instant>,
    ) -> Result<Session, SdkError> {
        let (token, remembered) = self
            .await_device_approval(server, request, retry_until)
            .await?;
        self.keep_session(server, token, Some(SignInMethod::Device), remembered)
            .await
    }

    /// Keep `token`, a new session on `server` made by `method` (`None`: a
    /// resume, which keeps the user's last method and place), under the
    /// user it is.
    pub(crate) async fn keep_session(
        &self,
        server: EndpointId,
        token: SessionId,
        method: Option<SignInMethod>,
        remembered: bool,
    ) -> Result<Session, SdkError> {
        self.keep_session_as(server, token, method, remembered, None)
            .await
    }

    /// [`Client::keep_session`], signed in with portable identity
    /// `portable` if `Some`: kept with it, to sign in again.
    pub(crate) async fn keep_session_as(
        &self,
        server: EndpointId,
        token: SessionId,
        method: Option<SignInMethod>,
        remembered: bool,
        portable: Option<PortableUserId>,
    ) -> Result<Session, SdkError> {
        let who = match self.call(server, Some(&token), Request::WhoAmI).await? {
            Reply::WhoAmI(who) => who,
            other => {
                return Err(SdkError::Protocol(format!(
                    "WhoAmI answered {}",
                    other.name()
                )));
            }
        };
        self.store_session(server, token, who, method, remembered, portable)
            .await
    }

    /// The rest of [`Client::keep_session_as`], once the server said who
    /// `token` is: kept under the user, as their profile here.
    ///
    /// The server was pinned when the sign-in was asked for, but may have
    /// been forgotten while it was on the way: checked again under
    /// `saving`, which `forget` holds as it unpins. Forgotten, the session
    /// is not kept but ended on the server, if a connection to it is open
    /// (best effort, in the background), and the sign-in is
    /// [`SdkError::NotPinned`].
    async fn store_session(
        &self,
        server: EndpointId,
        token: SessionId,
        who: spoolframe_protocol::WhoAmIReply,
        method: Option<SignInMethod>,
        remembered: bool,
        portable: Option<PortableUserId>,
    ) -> Result<Session, SdkError> {
        let spoolframe_protocol::WhoAmIReply { user, can_leave } = who;
        let storage = self.inner.storage.as_ref();
        let _saving = self.inner.saving.lock().await;
        let pinned = servers::load(storage)
            .await?
            .iter()
            .any(|s| s.endpoint_id == endpoint_key(&server));
        if !pinned {
            drop(_saving);
            tracing::info!(%server, "the server was forgotten during a sign-in; its session is not kept");
            self.log_out_in_background(server, token);
            return Err(SdkError::NotPinned(server.to_string()));
        }
        let mut stored = session::load(storage, &server).await?;
        let kept = StoredSession {
            token: Some(token.clone()),
            username: user.username.clone(),
            display_name: user.display_name.clone(),
            method,
            portable,
            admin: user.role == spoolframe_types::Role::Admin,
        };
        match (
            method,
            stored.iter_mut().find(|s| s.username == user.username),
        ) {
            // A resume: the same profile, in its place.
            (None, Some(old)) => {
                *old = StoredSession {
                    method: old.method,
                    portable: old.portable,
                    ..kept
                };
            }
            // Signing in again as the same user replaces the old session
            // here; the server keeps it until it expires or is revoked.
            _ => {
                stored.retain(|s| s.username != user.username);
                stored.push(kept);
            }
        }
        session::save(storage, &server, &stored).await?;
        drop(_saving);
        let session = Session {
            client: self.clone(),
            server,
            token,
            user,
            can_leave,
            remembered: Some(remembered),
            password_change_required: Arc::default(),
        };
        // A new session starts with nothing kept: its reads are its own
        // ([`crate::catalog_cache::Scope`]), as it may be locked, or see
        // otherwise, where the one before was not. What the user's older
        // sessions kept is let go: a replaced session reads past the
        // cache.
        self.inner.newest_tokens.lock().insert(
            (server, session.user.user_id.to_string()),
            session.token.clone(),
        );
        session.clear_catalog(&crate::catalog_cache::Clear::Everything);
        self.inner.downloads.session_made(&session);
        Ok(session)
    }

    /// End `token` on `server` if a connection to it is open now, without
    /// waiting for it and without dialling: a session not kept here is
    /// not left live there.
    fn log_out_in_background(&self, server: EndpointId, token: SessionId) {
        let open = self
            .inner
            .links
            .lock()
            .get(&server)
            .is_some_and(|link| link.open().is_some());
        if !open {
            return;
        }
        let client = self.clone();
        tokio::spawn(async move {
            if let Err(e) = client.call(server, Some(&token), Request::Logout).await {
                tracing::debug!(%server, error = %e, "could not end a session not kept");
            }
        });
    }

    /// "Who's watching": the users signed in on server `endpoint_id` from
    /// this device, as the server names them now. A session the server no
    /// longer knows is ended here: its user stays in
    /// [`Client::saved_profiles`], to sign in again. So is one the server
    /// signs the device out of while this runs ([`Client::signed_out`]):
    /// it is left out, not an error.
    pub async fn profiles(&self, endpoint_id: &EndpointKey) -> Result<Vec<Session>, SdkError> {
        let server = dial_id(endpoint_id)?;
        self.require_pinned(server).await?;
        let mut stored = session::load(self.inner.storage.as_ref(), &server).await?;
        Ok(self
            .sessions_of(server, &mut stored)
            .await?
            .unwrap_or_default())
    }

    /// [`Client::profiles`] of the sessions `stored` for `server`, as
    /// loaded: one that ended is ended here and left without its token in
    /// `stored` too, as it is now kept. `None` when none was asked of the
    /// server: no session was kept, or each kept one had already ended
    /// here, so the answer says nothing of whether the server is reached.
    pub(crate) async fn sessions_of(
        &self,
        server: EndpointId,
        stored: &mut [session::StoredSession],
    ) -> Result<Option<Vec<Session>>, SdkError> {
        let link = self.link(server);
        let mut profiles = Vec::new();
        let mut noted = Vec::new();
        let mut asked = false;
        for s in stored.iter_mut() {
            let Some(token) = s.token.clone() else {
                continue;
            };
            // A sign-out already ended it here: not asked. The server may
            // also sign the device out (close::SIGNED_OUT) while it is
            // asked: then the call is SignInRequired. Either ended as surely
            // as one the server answers Unauthenticated for, and the list
            // goes on.
            let answer = if link.has_ended(&token) {
                Err(SdkError::SignInRequired)
            } else {
                asked = true;
                self.call(server, Some(&token), Request::WhoAmI).await
            };
            match answer {
                Ok(Reply::WhoAmI(spoolframe_protocol::WhoAmIReply { user, can_leave })) => {
                    if s.note_user(&user) {
                        noted.push(user.clone());
                    }
                    let session = Session {
                        client: self.clone(),
                        server,
                        token,
                        user,
                        can_leave,
                        remembered: None,
                        password_change_required: Arc::default(),
                    };
                    self.inner.downloads.session_made(&session);
                    profiles.push(session);
                }
                // Unauthenticated, as the server answers it.
                Err(SdkError::SignInRequired) => {
                    tracing::info!(
                        user = s.username,
                        "a session has ended; keeping the profile"
                    );
                    self.end_session(server, &token).await?;
                    s.token = None;
                }
                Ok(other) => {
                    return Err(SdkError::Protocol(format!(
                        "WhoAmI answered {}",
                        other.name()
                    )));
                }
                Err(e) => return Err(e),
            }
        }
        // Every change the server told of, kept in one write. A note
        // that cannot be written fails nothing: the answer stands, and
        // the next one notes it again.
        if !noted.is_empty() {
            let kept = self
                .update_sessions(server, |stored| {
                    for user in &noted {
                        note_in(stored, user);
                    }
                })
                .await;
            match kept {
                Ok(()) => {
                    for user in &noted {
                        self.remember_noted(server, user);
                    }
                }
                Err(e) => {
                    tracing::warn!(%server, error = %e, "what the server said of its profiles was not kept");
                }
            }
        }
        Ok(asked.then_some(profiles))
    }

    /// Keep what the server just said of `user`'s role and display name
    /// on their profile for `server`, if one is saved: what
    /// [`crate::SavedProfile::admin`] says next, also offline. The same
    /// as last noted, nothing is read or written. A note that cannot be
    /// written is logged and fails nothing: it is a cache of the server's
    /// answer, which stands.
    pub(crate) async fn note_user(
        &self,
        server: EndpointId,
        user: &spoolframe_protocol::UserSummary,
    ) {
        let key = (server, user.username.clone());
        if self.inner.noted_users.lock().get(&key) == Some(&noted_of(user)) {
            return;
        }
        let kept = self
            .update_sessions(server, |stored| {
                note_in(stored, user);
            })
            .await;
        match kept {
            Ok(()) => self.remember_noted(server, user),
            Err(e) => {
                tracing::warn!(%server, user = user.username, error = %e, "what the server said of a profile was not kept");
            }
        }
    }

    fn remember_noted(&self, server: EndpointId, user: &spoolframe_protocol::UserSummary) {
        self.inner
            .noted_users
            .lock()
            .insert((server, user.username.clone()), noted_of(user));
    }

    /// Select the foreground profile. Listing profiles or making background
    /// requests never switches profiles or revokes another profile's PIN unlock.
    ///
    /// The person opened it: its server's [`ServerEntry::last_used_at`]
    /// is now. This is the only call that moves it.
    pub async fn activate_profile(
        &self,
        profile: &Session,
    ) -> Result<crate::ActiveProfile, SdkError> {
        let _activation = self.inner.activating.lock().await;
        if !Arc::ptr_eq(&self.inner, &profile.client.inner) {
            return Err(SdkError::InvalidInput(
                "profile belongs to another client".into(),
            ));
        }
        match self
            .call(
                profile.server,
                Some(&profile.token),
                Request::ActivateProfile,
            )
            .await?
        {
            Reply::Done => {
                self.note_used(profile.server).await;
                Ok(crate::ActiveProfile(profile.clone()))
            }
            other => Err(SdkError::Protocol(format!(
                "ActivateProfile answered {}",
                other.name()
            ))),
        }
    }

    /// A person opened a profile on saved server `server` just now: its
    /// `last_used_at_ms`. One that cannot be written is logged and fails
    /// nothing: the profile is open all the same.
    async fn note_used(&self, server: EndpointId) {
        let now = servers::now_ms();
        let noted = self
            .sighted(server, |saved, _| {
                saved.last_used_at_ms = Some(now);
                // Not where it is: no new addresses to dial.
                false
            })
            .await;
        if let Err(e) = noted {
            tracing::warn!(%server, error = %e, "when the server was last used was not kept");
        }
    }

    /// Everyone signed in on server `endpoint_id` from this device, and
    /// whether choosing them signs in by itself or asks for a password: for
    /// "Who's watching" before, or without, a connection. In the order
    /// they first signed in. Nothing here asks the server; use
    /// [`Client::profiles`] for the sessions that still work.
    pub async fn saved_profiles(
        &self,
        endpoint_id: &EndpointKey,
    ) -> Result<Vec<SavedProfile>, SdkError> {
        let server = dial_id(endpoint_id)?;
        let stored = session::load(self.inner.storage.as_ref(), &server).await?;
        Ok(stored.iter().map(SavedProfile::from).collect())
    }

    /// Take `username` off this device's "Who's watching" for server
    /// `endpoint_id`. A session kept for them is only forgotten here, not
    /// ended on the server: [`Session::sign_out`] does both.
    pub async fn forget_profile(
        &self,
        endpoint_id: &EndpointKey,
        username: &str,
    ) -> Result<(), SdkError> {
        let server = dial_id(endpoint_id)?;
        self.update_sessions(server, |stored| stored.retain(|s| s.username != username))
            .await?;
        self.inner
            .downloads
            .forget_playlists(&server.to_string(), Some(username))
            .await;
        Ok(())
    }

    /// Sign guest `id` out of this device: its credential, its device key
    /// and the state it brought go, and so does every session signed in
    /// as it, on every server, with its profile: off "Who's watching",
    /// and no longer the profile opened last. Each such session is ended
    /// on its server too, as far as it can be reached; it is dropped here
    /// whether or not. The servers stay saved. Other guests are
    /// untouched. Refused for an identity whose root is here
    /// ([`crate::Portable::forget`] is for that). Forgetting one not here
    /// does nothing.
    pub async fn forget_guest(&self, id: PortableUserId) -> Result<(), SdkError> {
        self.portable().forget_guest_here(id).await?;
        self.sign_out_identity(id).await?;
        tracing::info!(%id, "forgot a guest");
        Ok(())
    }

    /// Every session kept as portable identity `id`, on every saved
    /// server, ended there as far as the server answers in a few seconds,
    /// and dropped here, profile and all, whether or not; the profile
    /// opened last too if it was one. The servers stay.
    pub(crate) async fn sign_out_identity(&self, id: PortableUserId) -> Result<(), SdkError> {
        const SIGN_OUT: Duration = Duration::from_secs(5);
        let storage = self.inner.storage.as_ref();
        let servers: Vec<EndpointId> = servers::load(storage)
            .await?
            .iter()
            .filter_map(|saved| dial_id(&saved.endpoint_id).ok())
            .collect();
        // Each server's sessions read at once; theirs kept, by server.
        let loaded = futures_util::future::join_all(
            servers.iter().map(|server| session::load(storage, server)),
        )
        .await;
        let mut theirs: Vec<(EndpointId, Vec<StoredSession>)> = Vec::new();
        for (server, sessions) in servers.into_iter().zip(loaded) {
            let sessions: Vec<_> = sessions?
                .into_iter()
                .filter(|s| s.portable == Some(id))
                .collect();
            if !sessions.is_empty() {
                theirs.push((server, sessions));
            }
        }
        // Ended on every server at once, each given a few seconds.
        let ending = theirs.iter().flat_map(|(server, sessions)| {
            sessions.iter().filter_map(move |s| {
                let token = s.token.clone()?;
                Some(async move {
                    let ended = tokio::time::timeout(
                        SIGN_OUT,
                        self.call(*server, Some(&token), Request::Logout),
                    )
                    .await;
                    if !matches!(ended, Ok(Ok(_))) {
                        tracing::info!(%server, user = s.username, "a forgotten guest's session was not ended there; dropped here");
                    }
                })
            })
        });
        futures_util::future::join_all(ending).await;
        for (server, sessions) in &theirs {
            let endpoint_id = endpoint_key(server);
            let mut usernames: Vec<&str> = sessions.iter().map(|s| s.username.as_str()).collect();
            usernames.sort_unstable();
            usernames.dedup();
            for username in usernames {
                self.forget_last(&endpoint_id, username).await?;
                self.inner
                    .downloads
                    .forget_playlists(&endpoint_id.to_string(), Some(username))
                    .await;
            }
            self.update_sessions(*server, |stored| stored.retain(|s| s.portable != Some(id)))
                .await?;
        }
        Ok(())
    }

    /// Forget `username`'s session `token` on `server`, profile and all.
    ///
    /// A user has one record per server. It is this session's while it
    /// holds `token`, and also once its token is gone: the server's notice
    /// that the session ended ([`Client::end_session`],
    /// [`Client::end_every_session`]) can reach the device before the
    /// sign-out's own answer, and takes the token but keeps the profile.
    /// A record with another token is a newer sign-in, and stays.
    pub(crate) async fn drop_session(
        &self,
        server: EndpointId,
        username: &str,
        token: &SessionId,
    ) -> Result<(), SdkError> {
        self.update_sessions(server, |stored| {
            stored.retain(|s| {
                let ours = s.token.as_ref().is_none_or(|t| t == token);
                !(s.username == username && ours)
            })
        })
        .await
    }

    /// The server ended the session `token` on `server`: forget the token,
    /// and keep its user, who now signs in with a password.
    pub(crate) async fn end_session(
        &self,
        server: EndpointId,
        token: &SessionId,
    ) -> Result<(), SdkError> {
        self.update_sessions(server, |stored| {
            for s in stored {
                if s.token.as_ref() == Some(token) {
                    s.token = None;
                }
            }
        })
        .await
    }

    /// The server signed this device out (`close::SIGNED_OUT`): no session
    /// is left for it there. End every session kept for `server`, as
    /// [`Client::end_session`] does; the tokens that were kept.
    pub(crate) async fn end_every_session(
        &self,
        server: EndpointId,
    ) -> Result<Vec<SessionId>, SdkError> {
        let mut ended = Vec::new();
        self.update_sessions(server, |stored| {
            ended.extend(stored.iter_mut().filter_map(|s| s.token.take()));
        })
        .await?;
        Ok(ended)
    }

    async fn update_sessions(
        &self,
        server: EndpointId,
        change: impl FnOnce(&mut Vec<StoredSession>),
    ) -> Result<(), SdkError> {
        let storage = self.inner.storage.as_ref();
        let _saving = self.inner.saving.lock().await;
        let mut stored = session::load(storage, &server).await?;
        change(&mut stored);
        session::save(storage, &server, &stored).await?;
        Ok(())
    }

    /// Where server `endpoint_id`'s connection stands, and its changes.
    pub fn state(&self, endpoint_id: &EndpointKey) -> Result<StateWatch, SdkError> {
        Ok(self.link(dial_id(endpoint_id)?).watch())
    }

    /// Each time server `endpoint_id` signs this device out: it closed the
    /// connection because the device's last session there ended (signed
    /// out, revoked, its user disabled; [`spoolframe_protocol::close::SIGNED_OUT`]).
    /// The server sends that only once no session is left for this
    /// device, so by the time the watch fires every session kept for the
    /// server has been ended here, and their users stay on "Who's
    /// watching", to sign in again ([`Client::saved_profiles`]). A call in
    /// one of them is [`SdkError::SignInRequired`] without asking the
    /// server. The SDK does not dial again by itself: a device with no
    /// session has nothing to keep a connection for, and the server holds
    /// few of them. The next call dials.
    pub fn signed_out(&self, endpoint_id: &EndpointKey) -> Result<SignOutWatch, SdkError> {
        Ok(self.link(dial_id(endpoint_id)?).sign_outs())
    }

    pub(crate) fn link(&self, id: EndpointId) -> Arc<Link> {
        self.inner
            .links
            .lock()
            .entry(id)
            .or_insert_with(|| Link::new(id))
            .clone()
    }

    /// How this device reaches server `endpoint_id` now, without dialling:
    /// for a "Who's watching" screen, before any profile is chosen.
    /// [`ConnectionPath::Unknown`] when there is no connection to it.
    pub fn connection_path(&self, endpoint_id: &EndpointKey) -> Result<ConnectionPath, SdkError> {
        Ok(self.path_of(dial_id(endpoint_id)?))
    }

    /// The path of the connection to `id` now, without dialling.
    pub(crate) fn path_of(&self, id: EndpointId) -> ConnectionPath {
        self.link(id).path()
    }

    /// What `id` said in the latest connection's Hello.
    pub(crate) fn server_info(&self, id: EndpointId) -> Option<spoolframe_protocol::ServerInfo> {
        self.link(id).info()
    }

    /// Whether server `id` said it has `feature`, in its latest Hello;
    /// `None` before this device heard from it.
    pub(crate) fn server_has_feature(
        &self,
        id: EndpointId,
        feature: spoolframe_protocol::Feature,
    ) -> Option<bool> {
        self.link(id).has_feature(feature)
    }

    /// One request to `server` in `session`, within its time limit
    /// ([`Timeouts`]); see [`Client::on_connection`] for a connection
    /// that fails under it. The server's error is an [`SdkError`]
    /// ([`SdkError::from_server`]); [`Client::respond_aged`] has it as sent.
    // A plain fn that hands on `call_until`'s future, as `respond_aged`
    // is below: a forwarding `async fn` is one more future around every
    // request, and the SDK's deepest chains are near the query depth
    // rustc 1.98 and 1.99 allow.
    pub(crate) fn call<'a>(
        &'a self,
        server: EndpointId,
        session: Option<&'a SessionId>,
        request: Request,
    ) -> impl Future<Output = Result<Reply, SdkError>> + Send + 'a {
        self.call_until(server, session, request, None)
    }

    /// [`Client::call`], asked again until `retry_until` as
    /// [`Client::respond_until`] is.
    pub(crate) async fn call_until(
        &self,
        server: EndpointId,
        session: Option<&SessionId>,
        request: Request,
        retry_until: Option<tokio::time::Instant>,
    ) -> Result<Reply, SdkError> {
        match self
            .respond_until(server, session, request, retry_until, None)
            .await?
        {
            Response::Ok(reply) => Ok(reply),
            Response::Err(e) => Err(SdkError::from_server(e)),
        }
    }

    /// [`Client::call`], the server's error as it sent it: for a caller
    /// that acts on it first. With `aged`, where the player was and since
    /// when, for a `SavePosition`: its `ago_ms` is read as the request
    /// goes out, once the server's connection is there. A wait for the link (a
    /// reconnect, a dial) is time the player's place got older in, and
    /// what was watched elsewhere meanwhile must stay newer than it.
    pub(crate) fn respond_aged<'a>(
        &'a self,
        server: EndpointId,
        session: Option<&'a SessionId>,
        request: Request,
        aged: Option<crate::Place>,
    ) -> impl Future<Output = Result<Response, SdkError>> + Send + 'a {
        self.respond_until(server, session, request, None, aged)
    }

    /// [`Client::respond_aged`], asked again on a new connection, with the same
    /// operation id, each time a connection fails under it, until
    /// `retry_until` (rather than once): the server runs it once, and
    /// replays its answer to every ask after. Past `retry_until`, the
    /// transport error.
    ///
    /// Its span, `sdk.rpc`, holds each attempt's `sdk.exchange` and says
    /// how many there were and how it ended, `dropped` when the app gave
    /// up on it.
    #[tracing::instrument(
        target = "spoolframe_perf",
        level = "trace",
        name = "sdk.rpc",
        skip_all,
        fields(attempts = tracing::field::Empty, outcome = tracing::field::Empty)
    )]
    pub(crate) async fn respond_until(
        &self,
        server: EndpointId,
        session: Option<&SessionId>,
        request: Request,
        retry_until: Option<tokio::time::Instant>,
        aged: Option<crate::Place>,
    ) -> Result<Response, SdkError> {
        let mut outcome = crate::perf::Outcome::of_current();
        let answered = self
            .ask_until(server, session, request, retry_until, aged)
            .await;
        outcome.set(match &answered {
            Ok(Response::Err(_)) => "server_error",
            Ok(_) => "ok",
            Err(e) if e.is_transport() => "transport",
            Err(_) => "err",
        });
        answered
    }

    /// The app's trace a request made now is part of
    /// ([`ClientOptions::trace`]), if it gives one. Asked before any
    /// playback revision lock is taken, so a slow source never holds it.
    pub(crate) fn trace(&self) -> Option<String> {
        self.inner.trace.as_ref().and_then(TraceSource::current)
    }

    /// [`Client::call_until`]'s work, in its span.
    async fn ask_until(
        &self,
        server: EndpointId,
        session: Option<&SessionId>,
        mut request: Request,
        retry_until: Option<tokio::time::Instant>,
        aged: Option<crate::Place>,
    ) -> Result<Response, SdkError> {
        // Asked here, in this call's span: an app's source answers with
        // it, so the server's span is its child. And before the revision
        // lock below, so a slow source never holds it; other locks of
        // ours may be held (a first progress report's sequence lock).
        let trace = self.trace();
        let limit = self.inner.timeouts.of(&request);
        let handle = match &request {
            Request::ChangeSubtitle { handle, .. }
            | Request::ChangeAudio { handle, .. }
            | Request::ChangeQuality { handle, .. }
            | Request::SeekPlayback { handle, .. }
            | Request::StopPlayback { handle } => Some(handle.clone()),
            _ => None,
        };
        let state = handle
            .as_ref()
            .and_then(|handle| session.map(|session| self.revision_state(server, session, handle)));
        let mut guard = match &state {
            Some(state) => Some(state.lock().await),
            None => None,
        };
        if let (Some(guard), Some(handle), Some(session)) = (&mut guard, &handle, session)
            && guard.is_none()
        {
            **guard = Some(self.fetch_revision(server, session, handle).await?);
        }
        let link = self.link(server);
        self.not_signed_out(&link, session)?;
        let conn = link.connection(self).await?;
        // The place's age now that there is a connection to send it on.
        if let (Some(place), Request::SavePosition { ago_ms, .. }) = (aged, &mut request) {
            *ago_ms = age_ms(place);
        }
        let feature = request.feature();
        // Sent again on a new connection only where the server answers it
        // as it did the first: not one of the 0.22 operation ids to an
        // older server, which would do it again.
        let replayed =
            spoolframe_protocol::policy::server_replays(&request, &conn.info.server_version);
        let operation = (!retry_safe(&request))
            .then(|| operation_on(&conn))
            .transpose()?;
        let wire = RpcRequest {
            envelope: spoolframe_protocol::RequestEnvelope {
                session: session.cloned(),
                request,
            },
            operation,
            expected_revision: guard.as_ref().and_then(|guard| **guard),
            trace,
        };
        // The exact invocation, including its server incarnation and expiry,
        // is reused on a reconnect. A restarted server refuses it. An aged
        // save is the exception: sent again, it is as old as it is then
        // ([`aged_again`]).
        let sent = std::sync::atomic::AtomicBool::new(false);
        let mut attempts = 0_u32;
        let reply = loop {
            attempts += 1;
            tracing::Span::current().record("attempts", attempts);
            let reply = self
                .on_connection(server, session, replayed, |conn| {
                    let (wire, sent) = (&wire, &sent);
                    async move {
                        // A feature's calls are reached only through `On` or
                        // `Invited`; this stops one on a connection where it
                        // went off since, a reconnect's included, or by a
                        // path that skipped them.
                        if let Some(feature) = feature
                            && !conn.info.features.contains(feature)
                        {
                            return Err(SdkError::FeatureOff { feature });
                        }
                        let again = match aged {
                            Some(place)
                                if sent.swap(true, std::sync::atomic::Ordering::Relaxed) =>
                            {
                                aged_again(wire, place, &conn)?
                            }
                            _ => None,
                        };
                        conn.call(again.as_ref().unwrap_or(wire), limit).await
                    }
                })
                .await;
            match (reply, retry_until.filter(|_| replayed)) {
                (Err(e), Some(until))
                    if e.is_transport() && tokio::time::Instant::now() + ASK_AGAIN < until =>
                {
                    tracing::debug!(%server, error = %e, "asking again, as the same operation");
                    tokio::time::sleep(ASK_AGAIN).await;
                }
                (reply, _) => break reply?,
            }
        };
        if let (Some(revision), Some(session)) = (&reply.playback, session) {
            if let Some(guard) = &mut guard {
                **guard = Some(revision.revision);
            } else {
                *self
                    .revision_state(server, session, &revision.handle)
                    .lock()
                    .await = Some(revision.revision);
            }
        }
        if let Response::Err(spoolframe_protocol::Error::RevisionConflict { revision }) =
            &reply.response
            && let Some(guard) = &mut guard
        {
            **guard = Some(*revision);
        }
        Ok(reply.response)
    }

    fn revision_state(
        &self,
        server: EndpointId,
        session: &SessionId,
        handle: &spoolframe_protocol::PlaybackHandle,
    ) -> RevisionState {
        Self::cached_state(
            &self.inner.revisions,
            (
                server,
                session.expose().to_owned(),
                handle.as_str().to_owned(),
            ),
        )
    }

    fn cached_state(
        cache: &Mutex<HashMap<PlaybackKey, RevisionState>>,
        key: PlaybackKey,
    ) -> RevisionState {
        let mut revisions = cache.lock();
        // Evict only idle entries: a waiter must keep sharing its control
        // lock. Evicted handles recover their revision from the server.
        if revisions.len() >= 1024 {
            revisions.retain(|_, state| Arc::strong_count(state) > 1);
        }
        revisions.entry(key).or_default().clone()
    }

    pub(crate) async fn progress_sequence(
        &self,
        server: EndpointId,
        session: &SessionId,
        handle: &spoolframe_protocol::PlaybackHandle,
    ) -> Result<(u64, RevisionState), SdkError> {
        let state = Self::cached_state(
            &self.inner.progress_sequences,
            (
                server,
                session.expose().to_owned(),
                handle.as_str().to_owned(),
            ),
        );
        let mut sequence = state.lock().await;
        let previous = match *sequence {
            Some(sequence) => sequence,
            None => match self
                .call(
                    server,
                    Some(session),
                    Request::PlaybackProgressSequence {
                        handle: handle.clone(),
                    },
                )
                .await?
            {
                Reply::PlaybackProgressSequence { sequence } => sequence,
                other => {
                    return Err(SdkError::Protocol(format!(
                        "PlaybackProgressSequence answered {}",
                        other.name()
                    )));
                }
            },
        };
        let next = previous
            .checked_add(1)
            .ok_or_else(|| SdkError::Protocol("progress sequence exhausted".into()))?;
        *sequence = Some(next);
        drop(sequence);
        Ok((next, state))
    }

    async fn fetch_revision(
        &self,
        server: EndpointId,
        session: &SessionId,
        handle: &spoolframe_protocol::PlaybackHandle,
    ) -> Result<u64, SdkError> {
        let wire = RpcRequest {
            envelope: spoolframe_protocol::RequestEnvelope {
                session: Some(session.clone()),
                request: Request::PlaybackRevision {
                    handle: handle.clone(),
                },
            },
            operation: None,
            expected_revision: None,
            trace: None,
        };
        let reply = self
            .on_connection(server, Some(session), true, |conn| {
                let wire = &wire;
                async move { conn.call(wire, self.inner.timeouts.request).await }
            })
            .await?;
        match reply.response {
            Response::Ok(Reply::PlaybackRevision { revision }) => Ok(revision),
            Response::Err(error) => {
                if error == spoolframe_protocol::Error::Unauthenticated {
                    self.end_session(server, session).await?;
                }
                Err(SdkError::from_server(error))
            }
            Response::Ok(other) => Err(SdkError::Protocol(format!(
                "PlaybackRevision answered {}",
                other.name()
            ))),
        }
    }

    pub(crate) async fn playback_revision(
        &self,
        server: EndpointId,
        session: &SessionId,
        handle: &spoolframe_protocol::PlaybackHandle,
    ) -> Result<u64, SdkError> {
        let state = self.revision_state(server, session, handle);
        let mut revision = state.lock().await;
        if let Some(revision) = *revision {
            return Ok(revision);
        }
        let found = self.fetch_revision(server, session, handle).await?;
        *revision = Some(found);
        Ok(found)
    }

    /// A read at revision `used` the server refused because the playback
    /// is at `current`: it moved without a control reply saying so (one
    /// applied whose answer was lost, or a paired origin's move). The
    /// cache holds `current` from now on, unless a control call changed
    /// it meanwhile, which knows better. The revision to read at again.
    pub(crate) async fn revision_moved(
        &self,
        server: EndpointId,
        session: &SessionId,
        handle: &spoolframe_protocol::PlaybackHandle,
        used: u64,
        current: u64,
    ) -> u64 {
        let state = self.revision_state(server, session, handle);
        let mut revision = state.lock().await;
        match *revision {
            Some(cached) if cached != used => cached,
            _ => {
                *revision = Some(current);
                current
            }
        }
    }

    /// Run `exchange` on `server`'s connection. When the connection fails
    /// under it (no answer in time, a broken stream), it is asked for a
    /// `Ping`; unanswered, it is dropped, and the next call dials. Then an
    /// exchange that may be repeated (`retry`) runs once more, on a new
    /// connection. A connection that answers the `Ping` is kept: the
    /// server is alive and slow, and asking it again would not help.
    ///
    /// A connection the server closed because it signed the device out
    /// fails an exchange in `session` with [`SdkError::SignInRequired`],
    /// and the session is ended here. With no session, it is a lost
    /// connection like any other. A session a sign-out ended is not sent
    /// at all.
    ///
    /// Its span says whether the exchange ran again on a new connection
    /// (`retried`) after a probe found the first dead.
    #[tracing::instrument(
        target = "spoolframe_perf",
        level = "trace",
        name = "sdk.on_connection",
        skip_all,
        fields(retried = false)
    )]
    pub(crate) async fn on_connection<T, F, Fut>(
        &self,
        server: EndpointId,
        session: Option<&SessionId>,
        retry: bool,
        exchange: F,
    ) -> Result<T, SdkError>
    where
        F: Fn(Arc<ServerConnection>) -> Fut,
        Fut: Future<Output = Result<T, SdkError>>,
    {
        let link = self.link(server);
        self.not_signed_out(&link, session)?;
        let conn = link.connection(self).await?;
        self.not_signed_out(&link, session)?;
        let done = exchange(conn.clone()).await;
        let error = match self.after_sign_out(&link, session, done).await {
            Err(e) if e.is_transport() => e,
            done => return done,
        };
        let dead = self.drop_if_dead(&link, &conn).await;
        if !(dead && retry) {
            return Err(error);
        }
        tracing::debug!(%server, %error, "asking again on a new connection");
        tracing::Span::current().record("retried", true);
        let conn = link.connection(self).await?;
        self.not_signed_out(&link, session)?;
        let again = exchange(conn.clone()).await;
        let again = self.after_sign_out(&link, session, again).await;
        if again.as_ref().is_err_and(SdkError::is_transport) {
            self.drop_if_dead(&link, &conn).await;
        }
        again
    }

    /// [`SdkError::SignInRequired`] if the server signed this device out
    /// of `session`.
    fn not_signed_out(&self, link: &Link, session: Option<&SessionId>) -> Result<(), SdkError> {
        match session {
            Some(session) if link.has_ended(session) => Err(SdkError::SignInRequired),
            _ => Ok(()),
        }
    }

    /// `done`, an exchange's outcome, once a sign-out that cut it off is
    /// handled. An exchange fails with [`SdkError::SignInRequired`] only
    /// when the server closed its connection with `close::SIGNED_OUT`: a
    /// server's `Unauthenticated` is in its answer.
    async fn after_sign_out<T>(
        &self,
        link: &Link,
        session: Option<&SessionId>,
        done: Result<T, SdkError>,
    ) -> Result<T, SdkError> {
        match (done, session) {
            (Err(SdkError::SignInRequired), Some(session)) => {
                link.end([session.expose().to_owned()]);
                self.end_session(link.id(), session).await?;
                Err(SdkError::SignInRequired)
            }
            (Err(SdkError::SignInRequired), None) => Err(SdkError::Unreachable(format!(
                "{}: the connection closed as the device was signed out",
                link.id()
            ))),
            (done, _) => done,
        }
    }

    /// Drop `conn` if it does not answer a `Ping`; whether it was dropped.
    #[tracing::instrument(
        target = "spoolframe_perf",
        level = "trace",
        name = "sdk.probe",
        skip_all,
        fields(dead = tracing::field::Empty)
    )]
    async fn drop_if_dead(&self, link: &Link, conn: &Arc<ServerConnection>) -> bool {
        let dead = !conn.answers(self.inner.timeouts.ping).await;
        tracing::Span::current().record("dead", dead);
        if !dead {
            return false;
        }
        link.drop_dead(conn);
        true
    }

    /// Check the connections after the app was away: call it when the app
    /// comes back to the foreground (iOS and tvOS: on
    /// `sceneWillEnterForeground` or `applicationWillEnterForeground`), and
    /// after the device wakes from sleep or changes network (Linux: logind's
    /// `PrepareForSleep(false)`, a NetworkManager change).
    ///
    /// While the app was suspended, the server may have dropped its side
    /// of a connection that still looks open here. Each open connection is
    /// asked for a `Ping`; one that does not answer within
    /// [`Timeouts::ping`] is dropped and dialled again in the background,
    /// so the next request goes on a working one instead of waiting out
    /// its time limit. A server being dialled again after a lost
    /// connection, waiting between dials, is dialled at once: the network
    /// may be back. Servers with no connection otherwise are not dialled,
    /// but the next call to one whose last dial failed dials at once, not
    /// after the wait that failure began.
    /// Returns within about [`Timeouts::ping`]; it is cheap, and safe to
    /// call at any time.
    pub async fn resume(&self) {
        // The network may be another: a paired server not reached before
        // is dialled and waited for at its next start.
        self.inner.unreached.resumed();
        let links: Vec<Arc<Link>> = self.inner.links.lock().values().cloned().collect();
        let ping = self.inner.timeouts.ping;
        let mut checks = tokio::task::JoinSet::new();
        for link in links {
            let Some(conn) = link.open() else {
                if link.supervised() {
                    link.hurry();
                } else {
                    link.dial_now();
                }
                continue;
            };
            // Set before the ping, so a request sent now waits for it.
            let check = link.check();
            checks.spawn(async move {
                let _check = check;
                if !conn.answers(ping).await {
                    link.drop_dead(&conn);
                }
            });
        }
        while checks.join_next().await.is_some() {}
    }

    /// The relays to reach `id` through: none with its relays off
    /// ([`crate::relay_policy::RelayPolicy`]), else those it told (saved
    /// with `pinned`) and an invite's. One that is not a URL is left out:
    /// what a server tells is not trusted to be one.
    fn relays_of(&self, id: EndpointId, pinned: Option<&SavedServer>) -> Vec<RelayUrl> {
        if !self.inner.relay_policy.allows(&id) {
            return Vec::new();
        }
        let invited = self.inner.invite_relays.lock().get(&id).cloned();
        let mut urls: Vec<RelayUrl> = Vec::new();
        let told = pinned.map(|s| s.relays.clone()).unwrap_or_default();
        for relay in told.iter().chain(invited.iter().flatten()) {
            match relay.parse::<RelayUrl>() {
                Ok(url) if !urls.contains(&url) => urls.push(url),
                Ok(_) => {}
                Err(e) => tracing::debug!(
                    relay = redacted(relay),
                    error = %e,
                    "not a relay URL; left out"
                ),
            }
        }
        urls
    }

    /// Where server `id` is to be found now, of what a call can change
    /// between two dials without replacing its link: the LAN's record, the
    /// addresses given or an invite's, an invite's relays. A first dial
    /// that failed holds no call back once it is otherwise
    /// ([`crate::link::Link::connection`]).
    pub(crate) fn dial_hints(&self, id: EndpointId) -> DialHints {
        DialHints {
            heard: self.inner.discovery.get(&id).map(|h| h.addrs),
            manual: self.inner.manual.lock().get(&id).cloned(),
            relays: self.inner.invite_relays.lock().get(&id).cloned(),
        }
    }

    /// Dial `id`. Once it answers as itself, a saved server's name and
    /// addresses are refreshed; an unsaved one stays unsaved.
    ///
    /// Every address is dialled at once: what was given, what is heard on
    /// the LAN, and what is saved, with the relays and lookups. Iroh
    /// settles the handshake on the first answer, so an address where
    /// another key answers fails the whole dial; which addresses are saved
    /// is decided when they are saved ([`SavedServer::told`]), not here.
    pub(crate) async fn dial(&self, id: EndpointId) -> Result<ServerConnection, SdkError> {
        let saved = servers::load(self.inner.storage.as_ref()).await?;
        let pinned = saved.iter().find(|s| s.endpoint_id == endpoint_key(&id));
        let heard = self.inner.discovery.get(&id);
        let manual = self.inner.manual.lock().get(&id).cloned();
        // An invite with only relays names a server too, dialled
        // through them whatever the client's relays (see `reach`).
        let invited = self.inner.invite_relays.lock().contains_key(&id);
        if pinned.is_none() && heard.is_none() && manual.is_none() && !invited {
            return Err(SdkError::UnknownServer(id.to_string()));
        }
        let addrs = listed([
            manual.unwrap_or_default(),
            pinned.map(|s| s.user_addrs.clone()).unwrap_or_default(),
            heard.map(|h| h.addrs).unwrap_or_default(),
            pinned.map(SavedServer::addrs).unwrap_or_default(),
        ]);
        let last_path = pinned.and_then(|s| s.last_path);
        let relays = self.relays_of(id, pinned);
        let (at, started) = (SystemTime::now(), std::time::Instant::now());
        let dial = ServerConnection::dial(
            &self.inner.endpoint,
            endpoint_addr(id, &addrs, &relays),
            &self.inner.device,
            self.inner.experimental,
            self.inner.features,
            self.inner.language.as_deref(),
            &self.inner.timeouts,
        )
        .await;
        let dialled = endpoint_addr(id, &addrs, &relays)
            .addrs
            .iter()
            .filter_map(PathKind::of)
            .map(|(_, addr)| addr)
            .take(reachability::MAX_LISTED)
            .collect();
        let failed = dial.as_ref().err();
        let report = DialReport {
            at,
            took: serde_time::millis::whole(started.elapsed()),
            connected: failed.is_none(),
            stage: failed.map(|f| f.stage),
            error: failed.map(|f| f.error.to_string()),
            dialled,
            known: self.known_paths(id).await,
        };
        if let Some(failed) = failed {
            tracing::debug!(server = %id, stage = ?failed.stage, error = %failed.error, "dial failed");
            if failed.stage == DialStage::Handshake
                && let Some(path) = last_path
            {
                self.lost_path(id, path).await;
            }
        }
        self.inner.reach.dialled(id, report);
        let conn = dial.map_err(|f| f.error)?;
        // Where the server answered. Not what was heard before dialling:
        // when the endpoint resolves a server through mDNS while dialling,
        // that record is not passed on to the discovery subscription, so
        // the heard addresses may be the old ones.
        let mut fresh = conn.remote_addrs();
        if fresh.is_empty() {
            fresh = addrs;
        }
        self.inner.discovery.refresh(&id, &fresh);
        // Saved as seen: only where the connection reached the server, now
        // and later. An address dialled is not one reached, and kept as
        // seen it would never age out.
        let reached = conn.reached.clone();
        let saving = reached.borrow().clone();
        if let Err(e) = self
            .refresh(
                id,
                &conn.info.name,
                &conn.info.server_id,
                saving.clone(),
                conn.selected_addr(),
            )
            .await
        {
            conn.conn.close(0u32.into(), b"not the server pinned");
            return Err(e);
        }
        let save = tokio::spawn(save_reached(
            Arc::downgrade(&self.inner),
            id,
            reached,
            saving,
        ));
        let mut saves = self.inner.saves.lock();
        saves.retain(|s| !s.is_finished());
        saves.push(save);
        drop(saves);
        Ok(conn)
    }

    /// A saved server's name, as it answered now, that it answered now,
    /// and that it was reached at `addrs`, which join those known, over
    /// `path` ([`SavedServer::last_path`]). The key is the match, so a pin
    /// is never moved to another key.
    ///
    /// `server_id` is the server id it answered with: one pinned before
    /// must be it, or nothing is kept and the answer is
    /// [`SdkError::ServerIdChanged`]. A pin with no server id yet takes
    /// it now, as a first connect does.
    async fn refresh(
        &self,
        id: EndpointId,
        name: &str,
        server_id: &ServerId,
        addrs: Vec<SocketAddr>,
        path: Option<SocketAddr>,
    ) -> Result<(), SdkError> {
        let storage = self.inner.storage.as_ref();
        let _saving = self.inner.saving.lock().await;
        let mut saved = servers::load(storage).await?;
        let Some(server) = saved
            .iter_mut()
            .find(|s| s.endpoint_id == endpoint_key(&id))
        else {
            return Ok(());
        };
        match &server.server_id {
            Some(pinned) if !pinned.is(server_id) => {
                tracing::warn!(
                    server = %id,
                    %pinned,
                    now = %server_id,
                    "a saved server answered with another server id; refused"
                );
                return Err(SdkError::ServerIdChanged {
                    endpoint_id: endpoint_key(&id),
                    saved: pinned.to_string(),
                    now: server_id.clone(),
                });
            }
            Some(_) => {}
            None => server.server_id = Some(server_id.clone().into()),
        }
        server.name = name.to_owned();
        let now = servers::now();
        server.connected_over(path);
        server.saw(addrs, now);
        server.last_connected_at = Some(now);
        servers::save(storage, &saved).await?;
        self.inner.discovery.changed();
        Ok(())
    }

    /// A dial with `path`, saved server `id`'s last path, in it failed at
    /// the handshake: something answered and not as the server. The last
    /// path is the one address kept that the server's list may leave out
    /// ([`SavedServer::lost_path`]); were another key there, it would
    /// fail every dial with it, and nothing else would ever replace it.
    /// Any other failure (no network, no answer) keeps it.
    async fn lost_path(&self, id: EndpointId, path: SocketAddr) {
        let lost = self
            .sighted(id, |server, _| {
                server.last_path == Some(path) && server.lost_path()
            })
            .await;
        match lost {
            Ok(()) => {
                tracing::info!(server = %id, %path, "the handshake failed with the last path in the dial; it is the last path no more")
            }
            Err(e) => tracing::warn!(server = %id, error = %e, "the last path was not let go"),
        }
    }

    /// Saved server `id` was reached at `addrs` just now: they join those
    /// known. Nothing for a server not saved.
    async fn saw(&self, id: EndpointId, addrs: Vec<SocketAddr>) -> Result<(), SdkError> {
        self.sighted(id, |server, now| server.saw(addrs, now)).await
    }

    /// Saved server `id` told this device just now where it is (the
    /// `ServerAddresses` event): `addrs` replace the addresses it told
    /// before, `relays` the relays, and `lookup` where it publishes,
    /// which this device looks servers up at from now on. Nothing
    /// for a server not saved.
    pub(crate) async fn told(
        &self,
        id: EndpointId,
        addrs: Vec<SocketAddr>,
        relays: Vec<String>,
        lookup: Option<String>,
    ) -> Result<(), SdkError> {
        self.sighted(id, |server, now| {
            server.told_relays(relays, lookup);
            if let Some(url) = &server.lookup {
                self.look_up_at(url);
            }
            self.look_up_fallback(server);
            server.told(addrs, now)
        })
        .await
    }

    /// Look servers up at the pkarr relay `url` from now on, once:
    /// iroh asks it for a server's record by its key when what this device
    /// knows does not reach the server. A record is a hint only: the
    /// connection still proves the key.
    pub(crate) fn look_up_at(&self, url: &str) {
        let Ok(parsed) = url.parse::<url::Url>() else {
            tracing::debug!(
                url = redacted(url),
                "not a pkarr relay's URL; not looked up at"
            );
            return;
        };
        if !admit_lookup(&mut self.inner.lookups.lock(), url) {
            return;
        }
        let endpoint = &self.inner.endpoint;
        let Ok(services) = endpoint.address_lookup() else {
            return;
        };
        services.add(RelayFiltered::new(
            iroh::address_lookup::PkarrResolver::builder(parsed)
                .build(endpoint.tls_config().clone()),
            self.inner.relay_policy.clone(),
            url,
            self.inner.reach.clone(),
        ));
        tracing::debug!(url = redacted(url), "servers are looked up here too");
    }

    /// Every path iroh knows of for `id` now, from what it was given and
    /// what lookups found, and whether a connection uses it.
    async fn known_paths(&self, id: EndpointId) -> Vec<KnownPath> {
        let Some(info) = self.inner.endpoint.remote_info(id).await else {
            return Vec::new();
        };
        info.addrs()
            .filter_map(|a| {
                let (kind, addr) = PathKind::of(a.addr())?;
                Some(KnownPath {
                    kind,
                    addr,
                    active: matches!(a.usage(), iroh::endpoint::TransportAddrUsage::Active),
                })
            })
            .take(reachability::MAX_LISTED)
            .collect()
    }

    /// How this device stands with server `endpoint_id` now, for an app's
    /// "can't be reached" details: what it knows of the server, what each
    /// lookup last answered, how its last dial in this run went, and the
    /// paths of the connection open now. Never dials.
    ///
    /// Iroh does not say how each path of a failed dial fared: a dial's
    /// [`DialReport::known`] lists the paths it knew of, and its stage is
    /// where the dial as a whole stopped.
    ///
    /// [`SdkError::UnknownServer`] for a server this device knows nothing
    /// of: not saved, not heard on the LAN, named by no address or invite,
    /// and never dialled.
    pub async fn reachability(&self, endpoint_id: &EndpointKey) -> Result<Reachability, SdkError> {
        let id = dial_id(endpoint_id)?;
        let saved = servers::load(self.inner.storage.as_ref()).await?;
        let pinned = saved.iter().find(|s| s.endpoint_id == *endpoint_id);
        let heard = self.inner.discovery.get(&id);
        let hinted: Vec<String> = self
            .inner
            .manual
            .lock()
            .get(&id)
            .map(|a| a.iter().map(ToString::to_string).collect())
            .unwrap_or_default();
        let invite_relays = self
            .inner
            .invite_relays
            .lock()
            .get(&id)
            .cloned()
            .unwrap_or_default();
        let last_dial = self.inner.reach.last_dial(&id);
        let link = self.inner.links.lock().get(&id).cloned();
        if pinned.is_none()
            && heard.is_none()
            && hinted.is_empty()
            && invite_relays.is_empty()
            && last_dial.is_none()
            && link.is_none()
        {
            return Err(SdkError::UnknownServer(endpoint_id.to_owned().to_string()));
        }
        let mut lookups: Vec<String> = Vec::new();
        if self.inner.lan_discovery {
            lookups.push(MDNS_LOOKUP.to_owned());
        }
        let mut pkarr: Vec<String> = self.inner.lookups.lock().iter().cloned().collect();
        pkarr.sort();
        lookups.extend(pkarr);
        let live = link
            .as_ref()
            .and_then(|l| l.open())
            .map(|conn| live_paths(&conn.conn))
            .unwrap_or_default();
        let name = pinned
            .map(|s| s.name.clone())
            .or_else(|| link.as_ref().and_then(|l| l.info()).map(|i| i.name))
            .or_else(|| heard.as_ref().map(|h| h.name.clone()));
        Ok(Reachability {
            endpoint_id: *endpoint_id,
            name,
            saved: pinned.is_some(),
            addrs: pinned.map(reachability::saved_addrs).unwrap_or_default(),
            advertised_addrs: pinned
                .map(|s| s.advertised_addrs.iter().map(ToString::to_string).collect())
                .unwrap_or_default(),
            advertised_at: pinned.and_then(|s| s.advertised_at.map(servers::time)),
            relays: pinned.map(|s| s.relays.clone()).unwrap_or_default(),
            relays_edited: pinned.is_some_and(|s| s.relays_edited),
            lookup: pinned.and_then(|s| s.lookup.clone()),
            use_relays: pinned.and_then(|s| s.use_relays),
            relays_effective: self.inner.relay_policy.allows(&id),
            heard_on_lan: heard
                .map(|h| h.addrs.iter().map(ToString::to_string).collect())
                .unwrap_or_default(),
            hinted_addrs: hinted,
            invite_relays,
            lookups,
            lookup_results: self.inner.reach.lookups_of(&id),
            last_dial,
            last_connected_at: pinned.and_then(|s| s.last_connected_at.map(servers::time)),
            live,
        })
    }

    /// Look servers up at n0 too when saved `server` has no other way to
    /// it off the LAN ([`SavedServer::needs_n0_lookup`]): one saved while
    /// its relays and record were off, which turned them on since, is
    /// found again if it publishes there, without first reaching it on
    /// the LAN to hear its new relays.
    pub(crate) fn look_up_fallback(&self, server: &SavedServer) {
        if server.needs_n0_lookup(self.inner.relay_policy.default()) {
            self.look_up_at(servers::N0_LOOKUP);
        }
    }

    /// Change saved server `id` with `change`, given the time now, which
    /// says whether its addresses changed.
    async fn sighted(
        &self,
        id: EndpointId,
        change: impl FnOnce(&mut SavedServer, u64) -> bool,
    ) -> Result<(), SdkError> {
        let storage = self.inner.storage.as_ref();
        let _saving = self.inner.saving.lock().await;
        let mut saved = servers::load(storage).await?;
        let Some(server) = saved
            .iter_mut()
            .find(|s| s.endpoint_id == endpoint_key(&id))
        else {
            return Ok(());
        };
        let new = change(server, servers::now());
        servers::save(storage, &saved).await?;
        if new {
            self.inner.discovery.changed();
        }
        Ok(())
    }

    /// The portable identities this device holds the roots of.
    /// Every call shares one lock, so take them from here rather than
    /// making another [`Portable`] over the same storage.
    pub fn portable(&self) -> Portable {
        self.inner.portable.clone()
    }

    /// The screen as it is now: its mode (height, refresh rate), HDR and
    /// bit depth. Say it once the app knows it, and again whenever it
    /// changes (a TV switched to another mode, Match Dynamic Range): the
    /// SDK sends it with every plan, start and re-plan that names no
    /// display of its own ([`crate::PlaybackOptions::display`]), so a
    /// change counts from the next one. The device's capabilities
    /// (Hello's) stay its decoders' limits: the server plays within both.
    /// `None`: the device's capabilities alone.
    pub fn set_display(&self, display: Option<spoolframe_types::DisplayCapabilities>) {
        *self.inner.display.lock() = display;
    }

    /// The screen as the app last said it ([`Client::set_display`]).
    pub fn display(&self) -> Option<spoolframe_types::DisplayCapabilities> {
        self.inner.display.lock().clone()
    }

    /// This device's identity, as servers see it.
    pub fn id(&self) -> String {
        self.endpoint_id().to_string()
    }

    pub(crate) fn endpoint_id(&self) -> EndpointId {
        self.inner.endpoint.id()
    }

    /// Close the endpoint and every connection on it. The download
    /// manager stops first, keeping where each transfer got to.
    pub async fn close(&self) {
        self.inner.downloads.close().await;
        let links: Vec<_> = self
            .inner
            .links
            .lock()
            .drain()
            .map(|(_, link)| link)
            .collect();
        for link in links {
            link.close();
        }
        self.inner.endpoint.close().await;
        // Closed, each connection's last addresses reach its save task,
        // which then ends: wait for them, not past SAVES_END.
        let saves: Vec<_> = self.inner.saves.lock().drain(..).collect();
        let all = futures_util::future::join_all(saves);
        if tokio::time::timeout(SAVES_END, all).await.is_err() {
            tracing::warn!("closed before every address reached was saved");
        }
    }
}

/// The saved server, under another key than `id`, whose pinned server id is
/// `server_id`: the server `id` says it is, with its key replaced.
pub(crate) fn same_server<'a>(
    saved: &'a [SavedServer],
    id: EndpointId,
    server_id: &ServerId,
) -> Option<&'a SavedServer> {
    let id = endpoint_key(&id);
    saved
        .iter()
        .find(|s| s.endpoint_id != id && s.pinned_id() == Some(server_id))
}

/// How long [`Client::close`] waits for the addresses reached to be saved.
const SAVES_END: Duration = Duration::from_secs(5);

/// Save each address a connection to server `id` reaches from now on
/// (`reached`), past those in `saved`, until the connection closes or the
/// client is gone. An address reached before the server is saved is saved
/// with its pin, which reads `reached` under the same lock.
async fn save_reached(
    client: std::sync::Weak<Inner>,
    id: EndpointId,
    mut reached: tokio::sync::watch::Receiver<Vec<SocketAddr>>,
    mut saved: Vec<SocketAddr>,
) {
    while reached.changed().await.is_ok() {
        let new: Vec<SocketAddr> = reached
            .borrow_and_update()
            .iter()
            .filter(|a| !saved.contains(a))
            .copied()
            .collect();
        if new.is_empty() {
            continue;
        }
        let Some(inner) = client.upgrade() else {
            return;
        };
        match (Client { inner }).saw(id, new.clone()).await {
            Ok(()) => saved.extend(new),
            Err(e) => tracing::warn!(server = %id, error = %e, "cannot save where it was reached"),
        }
    }
}

/// The name mDNS goes by among [`Client::reachability`]'s lookups.
const MDNS_LOOKUP: &str = "mdns";

/// The paths of `conn` open now, the selected one first.
fn live_paths(conn: &iroh::endpoint::Connection) -> Vec<LivePath> {
    let paths = conn.paths();
    let mut live: Vec<LivePath> = paths
        .iter()
        .filter_map(|p| {
            let (kind, addr) = PathKind::of(p.remote_addr())?;
            Some(LivePath {
                kind,
                addr,
                rtt: serde_time::millis::whole(p.rtt()),
                selected: p.is_selected(),
            })
        })
        .collect();
    live.sort_by_key(|p| !p.selected);
    live
}

/// The most pkarr relays a client looks servers up at.
/// iroh cannot take a lookup service back once added, so each distinct URL
/// a server or invite names would otherwise add one for the client's life.
/// A household names one or two.
pub(crate) const MAX_LOOKUPS: usize = 8;

/// Whether `url` is a lookup to add: not added yet, and room for it.
fn admit_lookup(lookups: &mut std::collections::HashSet<String>, url: &str) -> bool {
    if lookups.contains(url) {
        return false;
    }
    if lookups.len() >= MAX_LOOKUPS {
        tracing::debug!(
            url = redacted(url),
            max = MAX_LOOKUPS,
            "too many pkarr relays; not looked up at"
        );
        return false;
    }
    lookups.insert(url.to_owned())
}

/// `new` then `known`, each once, at most `max`: the newest hints win,
/// so pasting link after link cannot grow them.
pub(crate) fn newest_first<T: PartialEq + Clone>(new: &[T], known: &[T], max: usize) -> Vec<T> {
    let mut kept: Vec<T> = Vec::new();
    for item in new.iter().chain(known) {
        if kept.len() == max {
            break;
        }
        if !kept.contains(item) {
            kept.push(item.clone());
        }
    }
    kept
}

/// The addresses of `groups`, in order, each once.
/// `addrs` and `relays` as a dial gives them to iroh for server `id`.
fn endpoint_addr(id: EndpointId, addrs: &[SocketAddr], relays: &[RelayUrl]) -> EndpointAddr {
    EndpointAddr::from_parts(
        id,
        addrs
            .iter()
            .copied()
            .map(TransportAddr::Ip)
            .chain(relays.iter().cloned().map(TransportAddr::Relay)),
    )
}

pub(crate) fn listed(groups: impl IntoIterator<Item = Vec<SocketAddr>>) -> Vec<SocketAddr> {
    let mut addrs: Vec<SocketAddr> = Vec::new();
    for addr in groups.into_iter().flatten() {
        if !addrs.contains(&addr) {
            addrs.push(addr);
        }
    }
    addrs
}

/// What [`Client::note_user`] keeps of `user`: whether admin, and the
/// display name.
fn noted_of(user: &spoolframe_protocol::UserSummary) -> (bool, String) {
    (
        user.role == spoolframe_types::Role::Admin,
        user.display_name.clone(),
    )
}

/// Note `user` on their profile among `stored`, if one is there.
fn note_in(stored: &mut [StoredSession], user: &spoolframe_protocol::UserSummary) {
    if let Some(s) = stored.iter_mut().find(|s| s.username == user.username) {
        s.note_user(user);
    }
}

/// How long [`Client::call_until`] waits before it asks again.
const ASK_AGAIN: Duration = Duration::from_millis(500);

/// The task keeping a device sign-in's session, until its waiter takes
/// what it kept ([`Client::await_device_sign_in_unless`]). Dropped before
/// that, the session it keeps is signed out once it is kept: no one
/// is left to hand it to.
struct Unclaimed(Option<tokio::task::JoinHandle<Result<Session, SdkError>>>);

impl Unclaimed {
    /// What the task kept, once it is done; then there is nothing left
    /// to sign out.
    async fn take(&mut self) -> Result<Result<Session, SdkError>, tokio::task::JoinError> {
        let done = self.0.as_mut().expect("taken once").await;
        self.0 = None;
        done
    }
}

impl Drop for Unclaimed {
    fn drop(&mut self) {
        let Some(keeping) = self.0.take() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    if let Ok(Ok(session)) = keeping.await {
                        session.discard().await;
                    }
                });
            }
            Err(_) => {
                tracing::warn!(
                    "a device sign-in given up outside a runtime; its session may be kept"
                );
            }
        }
    }
}

/// How long [`Client::await_device_sign_in`] asks a round again on new
/// connections, as the same operation, before it gives up.
pub const ROUND_RETRY: Duration = Duration::from_secs(60);

/// A server's key as an app holds it as text (pasted, scanned, from a
/// link, from Kotlin or Swift): what the SDK's calls take. The spellings
/// [`EndpointKey`]'s `FromStr` reads (iroh's: lowercase hex, or base32),
/// then a point on the curve, as iroh's `EndpointId` parse checked;
/// anything else is [`SdkError::UnknownServer`].
pub fn parse_server_key(text: &str) -> Result<EndpointKey, SdkError> {
    let key = text
        .parse::<EndpointKey>()
        .map_err(|e| SdkError::UnknownServer(format!("{text:?} is not a server key: {e}")))?;
    dial_id(&key)?;
    Ok(key)
}

/// `id`'s key, as the wire carries it.
pub(crate) fn endpoint_key(id: &EndpointId) -> EndpointKey {
    EndpointKey::from_bytes(*id.as_bytes())
}

/// The key `key` names, to dial: [`SdkError::UnknownServer`], as
/// [`parse_server_key`] says it, if its bytes are not a point on the curve.
pub(crate) fn dial_id(key: &EndpointKey) -> Result<EndpointId, SdkError> {
    EndpointId::from_bytes(key.as_bytes()).map_err(|e| {
        SdkError::UnknownServer(format!("{:?} is not a server key: {e}", key.to_string()))
    })
}

/// A key the SDK still keeps as text (the downloads' records), to dial:
/// [`parse_server_key`], then [`dial_id`].
pub(crate) fn dial_text(text: &str) -> Result<EndpointId, SdkError> {
    dial_id(&parse_server_key(text)?)
}

/// Changes of the server list; see [`Client::watch_servers`].
#[derive(Debug, Clone)]
pub struct ServersWatch(tokio::sync::watch::Receiver<u64>);

impl ServersWatch {
    /// Waits for the next change; `false` once the client is gone.
    pub async fn changed(&mut self) -> bool {
        self.0.changed().await.is_ok()
    }
}

/// Held across the device key's read and, when there is none, its
/// making and storing: two clients opened at once in this process on one
/// storage with no key yet make one, the second reading the first's.
/// Unheld, each made its own and the last written won at the next start,
/// so what the other signed in with no longer matched this device. The
/// [`Storage`] an app gives has no create-if-absent, so two processes
/// opening at once still race; one app process opens its first client
/// alone.
static MAKING_KEY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The device's key, made and stored only if storage says there is none.
/// In a task of its own, which holds [`MAKING_KEY`] to its end: an open
/// the app gives up on does not let go of the lock while its write is
/// still on its way (an app's storage writes on a thread of its own, which
/// a dropped call does not stop), so a second open never reads no key,
/// makes another, and has it written over by the first's.
async fn load_or_create_key(storage: Arc<dyn Storage>) -> Result<SecretKey, SdkError> {
    use tracing::Instrument as _;
    let making = tokio::spawn(
        async move {
            let _making = MAKING_KEY.lock().await;
            if let Some(bytes) = storage.secret(keys::ENDPOINT_KEY).await? {
                let bytes: [u8; 32] = bytes.try_into().map_err(|b: Vec<u8>| {
                    StorageError(format!(
                        "the device key is {} bytes, not 32; refusing to replace it",
                        b.len()
                    ))
                })?;
                return Ok(SecretKey::from_bytes(&bytes));
            }
            let key = SecretKey::generate();
            storage
                .set_secret(keys::ENDPOINT_KEY, Some(key.to_bytes().to_vec()))
                .await?;
            tracing::info!(id = %key.public(), "made this device's key");
            Ok(key)
        }
        .in_current_span(),
    );
    match making.await {
        Ok(made) => made,
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        Err(e) => Err(StorageError(format!("the device key's task ended: {e}")).into()),
    }
}

/// `url` as it may be logged: with no user, password, query or fragment,
/// which can carry a relay's credentials or a token. Its scheme, host,
/// port and path are what tell one relay from another. One that does not
/// parse is not shown at all.
pub(crate) fn redacted(url: &str) -> String {
    let Ok(mut url) = url.parse::<url::Url>() else {
        return "<not a URL>".to_owned();
    };
    // `data:`, `mailto:`: no host, and the rest may be anything.
    if url.cannot_be_a_base() {
        return format!("{}:", url.scheme());
    }
    // Fails only for a URL that cannot have them, which then has none.
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.into()
}

/// `url`, if it is a web page an app may open or show as a QR code: an
/// `http` or `https` URL with a host. A server sends it (`ServerInfo`,
/// `DeviceSignInStarted`), and a malicious one could send a `file:` or an
/// app's own scheme instead; that is dropped,
/// as if the server had no web UI.
pub(crate) fn web_page(url: Option<String>) -> Option<String> {
    let url = url?;
    if !is_web_page(&url) {
        tracing::warn!(
            url = redacted(&url),
            "the server's web_url is not an http(s) page; not used"
        );
        return None;
    }
    Some(url)
}

/// `scheme://host...` with an `http` or `https` scheme (any case) and a
/// host, and nothing an opener could read another way: no whitespace or
/// control characters. Parsed by hand, so the SDK (and the apps' lock
/// files) take no URL parser for it.
fn is_web_page(url: &str) -> bool {
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit('@').next().unwrap_or_default();
    let host = match host_port.strip_prefix('[') {
        // An IPv6 literal, `[::1]:7421`.
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => host_port.split(':').next().unwrap_or_default(),
    };
    !host.is_empty()
}

/// `signed` with an empty user handle as `None`: what an app gives when
/// its platform gave no handle is no handle on the wire, whichever way
/// the app says it.
pub(crate) fn without_empty_user_handle(mut signed: FinishPasskeySignIn) -> FinishPasskeySignIn {
    if signed.user_handle.as_ref().is_some_and(Vec::is_empty) {
        signed.user_handle = None;
    }
    signed
}

/// The names of saved servers not heard on the LAN that a server heard
/// there with the same name stands for: only a pin with no server id yet
/// is matched by name; one with an id is matched by that, and a name may
/// change freely.
fn away(saved: &[SavedServer], heard: &HashMap<EndpointId, Heard>) -> Vec<String> {
    saved
        .iter()
        .filter(|s| s.server_id.is_none())
        .filter(|s| dial_id(&s.endpoint_id).map_or(true, |id| !heard.contains_key(&id)))
        .map(|s| s.name.clone())
        .collect()
}

/// A server heard on the LAN and not saved, as [`Client::servers`] lists
/// it.
fn heard_entry(id: EndpointId, h: Heard) -> ServerEntry {
    ServerEntry {
        endpoint_id: endpoint_key(&id),
        fingerprint: fingerprint::fingerprint(id.as_bytes()),
        name: h.name,
        addrs: h.addrs,
        advertised_addrs: Vec::new(),
        relays: Vec::new(),
        advertised_at: None,
        pinned: false,
        verified: false,
        on_network: true,
        pinned_at: None,
        verified_at: None,
        last_connected_at: None,
        last_used_at: None,
        server_id: None,
        use_relays: None,
        relays_edited: false,
        user_addrs: Vec::new(),
    }
}

/// How long ago the player was at `place`, as a `SavePosition` says it:
/// `None` for just now.
fn age_ms(place: crate::Place) -> Option<u64> {
    Some(u64::try_from(place.ago().as_millis()).unwrap_or(u64::MAX)).filter(|ago| *ago > 0)
}

/// `wire`, an aged `SavePosition` sent before, as it is sent again on
/// `conn`: as old as `place` is now, not as it was at the first send. A
/// reconnect can take seconds, and another device's save meanwhile must
/// stay newer than this one. `None` when its age is unchanged.
///
/// A changed age is a changed request, so it goes under a new operation:
/// the server fingerprints the whole request, and refuses an id it has
/// seen with another body (`OperationConflict`) rather than replaying it.
/// If the first send did reach the server and only its answer was lost,
/// this one is a second save of the same place at the same moment, which
/// the server takes as the first (equal, or older and kept out).
fn aged_again(
    wire: &RpcRequest,
    place: crate::Place,
    conn: &ServerConnection,
) -> Result<Option<RpcRequest>, SdkError> {
    let Request::SavePosition { ago_ms, .. } = &wire.envelope.request else {
        return Ok(None);
    };
    let now = age_ms(place);
    if *ago_ms == now {
        return Ok(None);
    }
    let mut again = wire.clone();
    if let Request::SavePosition { ago_ms, .. } = &mut again.envelope.request {
        *ago_ms = now;
    }
    if again.operation.is_some() {
        again.operation = Some(operation_on(conn)?);
    }
    Ok(Some(again))
}

/// A new operation for a request that changes something, sent on `conn`:
/// its id, the server process it is begun with, and when it expires by
/// that server's clock.
fn operation_on(conn: &ServerConnection) -> Result<Operation, SdkError> {
    Ok(Operation {
        id: spoolframe_protocol::OperationId::from(crate::error::new_v7()?.to_string()),
        instance: conn.instance.id.clone(),
        expires_at_ms: conn
            .instance
            .time_ms
            .saturating_add(conn.greeted_at.elapsed().as_millis() as u64)
            .saturating_add(OPERATION_WINDOW_MS - 1000),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;

    use super::*;

    /// One grammar for a key's text: [`parse_server_key`] takes exactly the
    /// spellings iroh 1.6's `EndpointId` parse took, which every FFI call
    /// read keys with before, and reads them as the same key. A base32 pin
    /// still dials; uppercase hex is still refused.
    #[test]
    fn a_server_key_is_read_as_iroh_read_it() {
        let id = iroh::SecretKey::from_bytes(&[7; 32]).public();
        let hex = id.to_string();
        let base32 = data_encoding::BASE32_NOPAD.encode(id.as_bytes());
        // Hex of 32 bytes that are not a point on the curve.
        let off_curve = (0..=u8::MAX)
            .map(|n| [n; 32])
            .find(|bytes| EndpointId::from_bytes(bytes).is_err())
            .map(|bytes| data_encoding::HEXLOWER.encode(&bytes))
            .unwrap();
        let mut mixed = base32.to_ascii_lowercase();
        mixed.replace_range(..4, &base32[..4]);
        for text in [
            hex.clone(),
            hex.to_ascii_uppercase(),
            format!("{}{}", &hex[..32], hex[32..].to_ascii_uppercase()),
            base32.clone(),
            base32.to_ascii_lowercase(),
            mixed,
            format!("{base32}===="),
            base32[..51].to_owned(),
            hex[..62].to_owned(),
            off_curve,
            String::new(),
        ] {
            let iroh = <EndpointId as std::str::FromStr>::from_str(&text)
                .ok()
                .map(|id| endpoint_key(&id));
            assert_eq!(parse_server_key(&text).ok(), iroh, "{text:?}");
        }
    }

    /// FD-100: a whole download read goes out at once to an endpoint with
    /// the SDK's transport. The server writes one read's bytes on a
    /// stream the device has not read; the write finishes without the
    /// device reading anything, so no read waits on flow-control credit.
    /// At 2 MiB it blocked until the device read.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_whole_download_read_is_sent_before_the_device_reads() {
        const ALPN: &[u8] = b"spoolframe-test/fd-100/1";
        let server = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let device = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .transport_config(transport_config())
            .bind()
            .await
            .unwrap();
        let read = vec![7u8; usize::try_from(crate::downloads::READ).unwrap()];
        let serving = tokio::spawn({
            let server = server.clone();
            async move {
                let conn = server.accept().await.unwrap().await.unwrap();
                let (mut send, mut recv) = conn.accept_bi().await.unwrap();
                let mut asked = [0u8; 1];
                recv.read_exact(&mut asked).await.unwrap();
                send.write_all(&read).await.unwrap();
                send.finish().unwrap();
                (conn, send)
            }
        });
        let conn = device.connect(server.addr(), ALPN).await.unwrap();
        let (mut send, _unread) = conn.open_bi().await.unwrap();
        send.write_all(&[1]).await.unwrap();
        // Nothing is read on the device: the write must finish on its own.
        let written = tokio::time::timeout(Duration::from_secs(30), serving)
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "the server waited on credit for a {} MiB read",
                    crate::downloads::READ >> 20
                )
            });
        // And the server's task wrote it all and ended well.
        let _served = written.expect("the server wrote the read whole");
        conn.close(0u32.into(), b"done");
        device.close().await;
        server.close().await;
    }

    /// A storage whose reads of the device key wait a turn: two opens
    /// at once both read before either writes, as an app's Keychain or
    /// file storage can.
    #[derive(Default)]
    struct SlowKeyStorage(crate::storage::MemoryStorage);

    #[async_trait]
    impl Storage for SlowKeyStorage {
        async fn secret(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
            let read = self.0.secret(key).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            read
        }
        async fn set_secret(&self, key: &str, value: Option<Vec<u8>>) -> Result<(), StorageError> {
            self.0.set_secret(key, value).await
        }
        async fn data(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
            self.0.data(key).await
        }
        async fn set_data(&self, key: &str, value: Option<Vec<u8>>) -> Result<(), StorageError> {
            self.0.set_data(key, value).await
        }
    }

    /// Two clients opened at once on one storage with no device key yet
    /// are one device: they make one key, which storage keeps.
    #[tokio::test]
    async fn two_first_opens_at_once_make_one_device_key() {
        let storage: Arc<dyn Storage> = Arc::new(SlowKeyStorage::default());
        let (a, b) = tokio::join!(
            load_or_create_key(storage.clone()),
            load_or_create_key(storage.clone())
        );
        let (a, b) = (a.unwrap().public(), b.unwrap().public());
        let kept = load_or_create_key(storage).await.unwrap().public();
        assert_eq!((a, b), (kept, kept));
    }

    /// A storage whose writes run on a task of their own, as an app's
    /// storage behind the FFI writes on a thread of its own: a caller that
    /// stops waiting does not stop the write.
    #[derive(Default)]
    struct DetachedWrites(Arc<crate::storage::MemoryStorage>);

    #[async_trait]
    impl Storage for DetachedWrites {
        async fn secret(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
            self.0.secret(key).await
        }
        async fn set_secret(&self, key: &str, value: Option<Vec<u8>>) -> Result<(), StorageError> {
            let (storage, key) = (self.0.clone(), key.to_owned());
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(200)).await;
                storage.set_secret(&key, value).await
            })
            .await
            .expect("the write ends")
        }
        async fn data(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
            self.0.data(key).await
        }
        async fn set_data(&self, key: &str, value: Option<Vec<u8>>) -> Result<(), StorageError> {
            self.0.set_data(key, value).await
        }
    }

    /// An open given up on while its new device key is being written does
    /// not have that write replace the key a second open made and returned:
    /// the second waits for the first's key, and uses it.
    #[tokio::test]
    async fn an_open_given_up_on_does_not_replace_a_later_open_s_key() {
        let storage: Arc<dyn Storage> = Arc::new(DetachedWrites::default());
        let first = tokio::time::timeout(
            Duration::from_millis(50),
            load_or_create_key(storage.clone()),
        )
        .await;
        assert!(first.is_err(), "given up on while it writes");
        let second = load_or_create_key(storage.clone()).await.unwrap().public();
        tokio::time::sleep(Duration::from_millis(400)).await;
        let kept = load_or_create_key(storage).await.unwrap().public();
        assert_eq!(second, kept);
    }

    /// A relay's or a lookup's URL is logged with no credentials or
    /// token: only what tells one from another.
    #[test]
    fn a_logged_url_has_no_credentials_query_or_fragment() {
        assert_eq!(
            redacted("https://user:pa55@relay.example:8443/pkarr?token=t0k#f"),
            "https://relay.example:8443/pkarr"
        );
        assert_eq!(redacted("not a url with pa55"), "<not a URL>");
    }

    /// A URL with no host (`data:`, `mailto:`) is all payload after its
    /// scheme: only the scheme is logged.
    #[test]
    fn a_logged_url_with_no_host_is_its_scheme_alone() {
        assert_eq!(redacted("data:text/plain,t0ken"), "data:");
        assert_eq!(redacted("mailto:mum:pa55@example.com"), "mailto:");
    }

    /// P6-07, glm E-3: hints from link after link do not pile up.
    #[test]
    fn newest_hints_win_and_are_held_to_the_limit() {
        let known: Vec<u32> = (0..40).collect();
        let kept = newest_first(&[100, 3, 101], &known, 32);
        assert_eq!(kept.len(), 32);
        assert_eq!(&kept[..4], &[100, 3, 101, 0]);
        assert!(!kept.contains(&39));
    }

    /// P6-07, glm E-3: each pkarr relay is added once, and at most
    /// MAX_LOOKUPS of them, however many servers or links name one.
    #[test]
    fn lookups_are_added_once_and_at_most_the_limit() {
        let mut lookups = std::collections::HashSet::new();
        assert!(admit_lookup(&mut lookups, "https://dns.iroh.link/pkarr"));
        assert!(!admit_lookup(&mut lookups, "https://dns.iroh.link/pkarr"));
        let admitted = (0..20)
            .filter(|n| admit_lookup(&mut lookups, &format!("https://pkarr{n}.example.net/")))
            .count();
        assert_eq!(admitted, MAX_LOOKUPS - 1);
        assert_eq!(lookups.len(), MAX_LOOKUPS);
    }
    use crate::storage::MemoryStorage;

    use crate::test_fixtures::device;

    /// Heard servers are fingerprinted from their key, saved ones from the
    /// key as iroh prints it: the same code either way.
    #[test]
    fn a_key_and_its_printed_form_have_one_fingerprint() {
        let id = SecretKey::generate().public();
        assert_eq!(
            Some(fingerprint::fingerprint(id.as_bytes())),
            id.to_string()
                .parse::<EndpointKey>()
                .ok()
                .map(|key| key.fingerprint())
        );
    }

    /// P8-04: a paired server's relays are held with a play token for as
    /// long as a play holds them, and leave the relay map once the last
    /// play lets go: a later connection to them presents no token used up.
    #[tokio::test]
    async fn a_play_token_s_relays_go_once_no_play_holds_them() {
        let client = Client::open_with_options(
            Arc::new(MemoryStorage::default()),
            device(),
            ClientOptions {
                lan_discovery: false,
                relays: true,
                ..ClientOptions::default()
            },
        )
        .await
        .unwrap();
        let home = SecretKey::generate().public();
        let paired = SecretKey::generate().public();
        let relay = "https://relay.example.net./";
        client.remember_paired_server(home, paired, &[], &[relay.into()]);
        let url: RelayUrl = relay.parse().unwrap();
        let first = client
            .hold_play_token(paired, &"one".into())
            .await
            .expect("held");
        let second = client
            .hold_play_token(paired, &"two".into())
            .await
            .expect("held");
        drop(first);
        assert_eq!(
            client.inner.play_relays.lock().get(&paired),
            Some(&1),
            "another play holds it"
        );
        drop(second);
        assert!(client.inner.play_relays.lock().is_empty());
        // Taken from the map off the drop, on the runtime.
        let mut gone = false;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            // Asked by putting a stand-in in, which says what was there.
            let config = Arc::new(iroh::RelayConfig::new(url.clone(), None));
            if client
                .inner
                .endpoint
                .insert_relay(url.clone(), config)
                .await
                .is_none()
            {
                gone = true;
                break;
            }
        }
        assert!(gone, "the relay left the map");
        client.close().await;
    }

    /// A user signed in again here gets a new token: what the catalog
    /// cache kept for them, each entry with the old session to read it
    /// again with, is let go, and read anew with the new one.
    #[tokio::test]
    async fn a_session_replaced_lets_go_what_the_cache_kept_with_the_old() {
        let storage = Arc::new(MemoryStorage::default());
        let options = ClientOptions {
            lan_discovery: false,
            catalog_cache: Some(Default::default()),
            ..ClientOptions::default()
        };
        let client = Client::open_with_options(storage.clone(), device(), options)
            .await
            .unwrap();
        let id = SecretKey::generate().public();
        let pinned: SavedServer = serde_json::from_value(serde_json::json!({
            "name": "Home",
            "endpoint_id": id.to_string(),
        }))
        .unwrap();
        servers::save(storage.as_ref(), &[pinned]).await.unwrap();
        let catalog = client.inner.catalog.clone().unwrap();
        let scope = crate::catalog_cache::Scope {
            server: id.to_string(),
            user: "local:1".into(),
            session: 0,
        };
        let kept = catalog
            .read(&scope, crate::CatalogKey::Libraries, || async {
                Ok(crate::catalog_cache::Value::Libraries(Vec::new()))
            })
            .await;
        assert!(kept.is_ok());
        let user = serde_json::from_value(serde_json::json!({
            "user_id": "local:1",
            "username": "sam",
            "display_name": "Sam",
            "role": "user",
            "locked": false,
            "pin": null,
            "portable": [],
        }))
        .unwrap();
        client
            .store_session(
                id,
                SessionId::from("a-new-token"),
                spoolframe_protocol::WhoAmIReply {
                    user,
                    can_leave: true,
                },
                Some(SignInMethod::Password),
                false,
                None,
            )
            .await
            .unwrap();
        assert_eq!(catalog.len(), 0, "kept with the old token");
        client.close().await;
    }

    /// A profile resumed here, or signed in again as the same user, with
    /// the same role or another, lets go of what the catalog cache kept
    /// for them: the new session starts with nothing kept, as it may be
    /// locked where the one before was not.
    #[tokio::test]
    async fn the_same_user_again_lets_go_what_the_cache_kept() {
        let storage = Arc::new(MemoryStorage::default());
        let options = ClientOptions {
            lan_discovery: false,
            catalog_cache: Some(Default::default()),
            ..ClientOptions::default()
        };
        let client = Client::open_with_options(storage.clone(), device(), options)
            .await
            .unwrap();
        let id = SecretKey::generate().public();
        let pinned: SavedServer = serde_json::from_value(serde_json::json!({
            "name": "Home",
            "endpoint_id": id.to_string(),
        }))
        .unwrap();
        servers::save(storage.as_ref(), &[pinned]).await.unwrap();
        let catalog = client.inner.catalog.clone().unwrap();
        let scope = crate::catalog_cache::Scope {
            server: id.to_string(),
            user: "local:1".into(),
            session: 0,
        };
        let store = |token: &str, role: &str, method: Option<SignInMethod>| {
            let user = serde_json::from_value(serde_json::json!({
                "user_id": "local:1",
                "username": "sam",
                "display_name": "Sam",
                "role": role,
                "locked": false,
                "pin": null,
                "portable": [],
            }))
            .unwrap();
            client.store_session(
                id,
                SessionId::from(token),
                spoolframe_protocol::WhoAmIReply {
                    user,
                    can_leave: true,
                },
                method,
                true,
                None,
            )
        };
        store("first", "user", Some(SignInMethod::Password))
            .await
            .unwrap();
        let kept = catalog
            .read(&scope, crate::CatalogKey::Libraries, || async {
                Ok(crate::catalog_cache::Value::Libraries(Vec::new()))
            })
            .await;
        assert!(kept.is_ok());
        store("resumed", "user", None).await.unwrap();
        assert_eq!(catalog.len(), 0, "kept across a resume");
        let kept = catalog
            .read(&scope, crate::CatalogKey::Libraries, || async {
                Ok(crate::catalog_cache::Value::Libraries(Vec::new()))
            })
            .await;
        assert!(kept.is_ok());
        store("again", "user", Some(SignInMethod::Password))
            .await
            .unwrap();
        assert_eq!(catalog.len(), 0, "kept across the same user again");
        assert_eq!(
            client
                .inner
                .newest_tokens
                .lock()
                .get(&(id, "local:1".to_owned())),
            Some(&SessionId::from("again"))
        );
        let kept = catalog
            .read(&scope, crate::CatalogKey::Libraries, || async {
                Ok(crate::catalog_cache::Value::Libraries(Vec::new()))
            })
            .await;
        assert!(kept.is_ok());
        store("admin", "admin", None).await.unwrap();
        assert_eq!(catalog.len(), 0, "kept across a change of role");
        client.close().await;
    }

    /// A session kept by the app after its user signed in again here (a
    /// sign-out, then a sign-in): a read it makes that the cache cannot
    /// answer asks with its own token, never the newer session's, so a
    /// revoked one is refused as it is uncached (review of PR #87).
    #[tokio::test]
    async fn a_cold_read_asks_with_the_caller_s_own_token() {
        let storage = Arc::new(MemoryStorage::default());
        let options = ClientOptions {
            lan_discovery: false,
            catalog_cache: Some(Default::default()),
            ..ClientOptions::default()
        };
        let client = Client::open_with_options(storage.clone(), device(), options)
            .await
            .unwrap();
        let id = SecretKey::generate().public();
        let pinned: SavedServer = serde_json::from_value(serde_json::json!({
            "name": "Home",
            "endpoint_id": id.to_string(),
        }))
        .unwrap();
        servers::save(storage.as_ref(), &[pinned]).await.unwrap();
        let store = |token: &str| {
            let user = serde_json::from_value(serde_json::json!({
                "user_id": "local:1",
                "username": "sam",
                "display_name": "Sam",
                "role": "user",
                "locked": false,
                "pin": null,
                "portable": [],
            }))
            .unwrap();
            client.store_session(
                id,
                SessionId::from(token),
                spoolframe_protocol::WhoAmIReply {
                    user,
                    can_leave: true,
                },
                Some(SignInMethod::Password),
                true,
                None,
            )
        };
        let old = store("revoked").await.unwrap();
        store("replacement").await.unwrap();
        let asked_with = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let asking = asked_with.clone();
        old.cached(
            crate::CatalogKey::Libraries,
            move |s| {
                asking.lock().push(s.token.expose().to_owned());
                async { Ok(Vec::new()) }
            },
            crate::catalog_cache::Value::Libraries,
            |value| match value {
                crate::catalog_cache::Value::Libraries(libraries) => Some(libraries),
                _ => None,
            },
        )
        .await
        .unwrap();
        assert_eq!(*asked_with.lock(), ["revoked"]);
        client.close().await;
    }

    /// A client with the catalog cache on, and a server pinned there.
    async fn cached_client() -> (Client, EndpointId) {
        let storage = Arc::new(MemoryStorage::default());
        let options = ClientOptions {
            lan_discovery: false,
            catalog_cache: Some(Default::default()),
            ..ClientOptions::default()
        };
        let client = Client::open_with_options(storage.clone(), device(), options)
            .await
            .unwrap();
        let id = SecretKey::generate().public();
        let pinned: SavedServer = serde_json::from_value(serde_json::json!({
            "name": "Home",
            "endpoint_id": id.to_string(),
        }))
        .unwrap();
        servers::save(storage.as_ref(), &[pinned]).await.unwrap();
        (client, id)
    }

    /// Sam's session `token` on `id`, kept as signed in with `method`.
    async fn store_sam(
        client: &Client,
        id: EndpointId,
        token: &str,
        locked: bool,
        method: Option<SignInMethod>,
    ) -> Session {
        let user = serde_json::from_value(serde_json::json!({
            "user_id": "local:1",
            "username": "sam",
            "display_name": "Sam",
            "role": "user",
            "locked": locked,
            "pin": null,
            "portable": [],
        }))
        .unwrap();
        let who = spoolframe_protocol::WhoAmIReply {
            user,
            can_leave: true,
        };
        client
            .store_session(id, SessionId::from(token), who, method, true, None)
            .await
            .unwrap()
    }

    /// `session`'s libraries through the cache; a read that asks the
    /// server adds the token it asks with to `asked_with`.
    async fn read_libraries(session: Session, asked_with: &Arc<parking_lot::Mutex<Vec<String>>>) {
        let asking = asked_with.clone();
        session
            .cached(
                crate::CatalogKey::Libraries,
                move |s| {
                    asking.lock().push(s.token.expose().to_owned());
                    async { Ok(Vec::new()) }
                },
                crate::catalog_cache::Value::Libraries,
                |value| match value {
                    crate::catalog_cache::Value::Libraries(libraries) => Some(libraries),
                    _ => None,
                },
            )
            .await
            .unwrap();
    }

    /// The same session kept by the app after its user signed in again:
    /// what the newer session read into the cache is not its answer. It
    /// asks with its own token, which the server checks.
    #[tokio::test]
    async fn a_replaced_session_is_not_answered_from_the_newer_one_s_reads() {
        let (client, id) = cached_client().await;
        let password = Some(SignInMethod::Password);
        let old = store_sam(&client, id, "revoked", false, password).await;
        let new = store_sam(&client, id, "replacement", false, password).await;
        let asked_with = Arc::default();
        read_libraries(new, &asked_with).await;
        read_libraries(old, &asked_with).await;
        assert_eq!(*asked_with.lock(), ["replacement", "revoked"]);
        client.close().await;
    }

    /// The user's session read the catalog, then a session of theirs that
    /// starts locked replaced it: the new one's first read asks the
    /// server, which checks its lock, and is not answered with what the
    /// unlocked one read.
    #[tokio::test]
    async fn a_locked_replacement_s_first_read_is_not_answered_from_the_old_session_s() {
        let (client, id) = cached_client().await;
        let asked_with = Arc::default();
        let unlocked = store_sam(&client, id, "unlocked", false, None).await;
        read_libraries(unlocked, &asked_with).await;
        let locked = store_sam(&client, id, "locked", true, None).await;
        read_libraries(locked, &asked_with).await;
        assert_eq!(*asked_with.lock(), ["unlocked", "locked"]);
        client.close().await;
    }

    /// C3: the server is forgotten while a sign-in is on the way, and the
    /// reply comes after: its session is not kept for a server no longer
    /// pinned.
    #[tokio::test]
    async fn a_session_whose_server_was_forgotten_meanwhile_is_not_kept() {
        let storage = Arc::new(MemoryStorage::default());
        let client = Client::open(storage.clone(), device()).await.unwrap();
        let id = SecretKey::generate().public();
        let pinned: SavedServer = serde_json::from_value(serde_json::json!({
            "name": "Home",
            "endpoint_id": id.to_string(),
        }))
        .unwrap();
        servers::save(storage.as_ref(), &[pinned]).await.unwrap();
        // Pinned when the sign-in was asked for...
        client.require_pinned(id).await.unwrap();
        // ...and forgotten before its reply was kept.
        client
            .forget(&crate::client::endpoint_key(&id))
            .await
            .unwrap();
        let user = serde_json::from_value(serde_json::json!({
            "user_id": "local:1",
            "username": "sam",
            "display_name": "Sam",
            "role": "user",
            "locked": false,
            "pin": null,
            "portable": [],
        }))
        .unwrap();
        let kept = client
            .store_session(
                id,
                SessionId::from("a-token"),
                spoolframe_protocol::WhoAmIReply {
                    user,
                    can_leave: true,
                },
                Some(SignInMethod::Password),
                false,
                None,
            )
            .await;
        assert!(matches!(kept, Err(SdkError::NotPinned(_))), "{kept:?}");
        let stored = session::load(storage.as_ref(), &id).await.unwrap();
        assert!(stored.is_empty(), "{} sessions kept", stored.len());
        client.close().await;
    }

    /// Memory storage whose session secrets cannot be written once
    /// `broken`: a crash between two writes, as the next run sees it.
    #[derive(Default)]
    struct SessionsUnwritable {
        inner: MemoryStorage,
        broken: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl Storage for SessionsUnwritable {
        async fn secret(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
            self.inner.secret(key).await
        }
        async fn set_secret(&self, key: &str, value: Option<Vec<u8>>) -> Result<(), StorageError> {
            if key.starts_with("sessions/") && self.broken.load(Ordering::SeqCst) {
                return Err(StorageError("crashed".into()));
            }
            self.inner.set_secret(key, value).await
        }
        async fn data(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
            self.inner.data(key).await
        }
        async fn set_data(&self, key: &str, value: Option<Vec<u8>>) -> Result<(), StorageError> {
            self.inner.set_data(key, value).await
        }
    }

    /// C4: `forget` clears the sessions before the pin, so stopping in
    /// between leaves a pinned server, never a session token for a server
    /// no longer saved.
    #[tokio::test]
    async fn a_forget_cut_short_leaves_the_pin_not_an_orphaned_session() {
        let storage = Arc::new(SessionsUnwritable::default());
        let client = Client::open(storage.clone(), device()).await.unwrap();
        let id = SecretKey::generate().public();
        let pinned: SavedServer = serde_json::from_value(serde_json::json!({
            "name": "Home",
            "endpoint_id": id.to_string(),
        }))
        .unwrap();
        servers::save(storage.as_ref(), &[pinned]).await.unwrap();
        storage
            .set_secret(&keys::sessions(&id.to_string()), Some(b"[]".to_vec()))
            .await
            .unwrap();
        storage.broken.store(true, Ordering::SeqCst);
        assert!(
            client
                .forget(&crate::client::endpoint_key(&id))
                .await
                .is_err()
        );
        let saved = servers::load(storage.as_ref()).await.unwrap();
        assert!(
            saved.iter().any(|s| s.endpoint_id == endpoint_key(&id)),
            "the pin went before its sessions"
        );
        client.close().await;
    }

    #[tokio::test]
    async fn the_key_is_the_same_after_reopening() {
        let storage = Arc::new(MemoryStorage::default());
        let first = Client::open(storage.clone(), device()).await.unwrap();
        let id = first.id();
        first.close().await;
        let again = Client::open(storage, device()).await.unwrap();
        assert_eq!(again.id(), id);
        again.close().await;
    }

    /// Secrets cannot be read; counts writes.
    #[derive(Default)]
    struct Locked {
        writes: AtomicUsize,
    }

    #[async_trait]
    impl Storage for Locked {
        async fn secret(&self, _: &str) -> Result<Option<Vec<u8>>, StorageError> {
            Err(StorageError("the keyring is locked".into()))
        }
        async fn set_secret(&self, _: &str, _: Option<Vec<u8>>) -> Result<(), StorageError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn data(&self, _: &str) -> Result<Option<Vec<u8>>, StorageError> {
            Ok(None)
        }
        async fn set_data(&self, _: &str, _: Option<Vec<u8>>) -> Result<(), StorageError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn unreadable_storage_is_an_error_and_no_key_is_made() {
        let storage = Arc::new(Locked::default());
        let err = Client::open(storage.clone(), device()).await.unwrap_err();
        assert_eq!(
            err,
            SdkError::Storage(StorageError("the keyring is locked".into()))
        );
        assert_eq!(storage.writes.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_damaged_key_is_an_error_not_a_new_key() {
        let storage = Arc::new(MemoryStorage::default());
        storage
            .set_secret(keys::ENDPOINT_KEY, Some(vec![1, 2, 3]))
            .await
            .unwrap();
        assert!(matches!(
            Client::open(storage.clone(), device()).await,
            Err(SdkError::Storage(_))
        ));
        assert_eq!(
            storage.secret(keys::ENDPOINT_KEY).await.unwrap(),
            Some(vec![1, 2, 3])
        );
    }
}
