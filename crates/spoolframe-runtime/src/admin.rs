//! The admin API server: JSON-RPC over WebSocket on TCP (ARCHITECTURE
//! §35), as kiln and scribe serve theirs. The listener's HTTP
//! side (the browser's sign-in, the pages) is `crate::admin_http`.
//!
//! On every interface by default (P3-10): passwords and session tokens
//! cross it in clear, so the expectation is a TLS reverse proxy in front
//! (`admin.public_url`). Plain HTTP on the LAN reaches the setup code and
//! the wizard; staying signed in there needs `admin.insecure_cookies`.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, OnceLock};

use jsonrpsee::Extensions;
use jsonrpsee::core::{RpcResult, async_trait};
use jsonrpsee::server::ServerHandle;
use jsonrpsee::types::ErrorObjectOwned;
use serde_json::json;
use spoolframe_admin_api::OneTimePassword;
use spoolframe_admin_api::ShowType;
use spoolframe_admin_api::{
    Activity, DnsRecord, LogPage, LogQuery, MetricsEndpointStatus, OtlpStatus, PlexServerActivity,
    RefusedScrape, ResourceAttribute, TelemetryStatus, UserSessionCount,
};
use spoolframe_admin_api::{
    AdminAction, AdminActionKind, AdminApiServer, CatalogHit, Credentials, CustomField,
    DeviceEntry, DeviceSignIn, DiscoveredPlex, FieldWidget, LibrariesOverview, LibraryPathCheck,
    LoggedIn, MeApiServer, NewUser, PasskeyChallenge, PasskeyEntry, PasskeyHost, PasskeySetupBegin,
    PasskeySetupFinish, PasswordChange, PathCheckRun, PathFailures, PathMappingEntry, PathReport,
    PlexAccountServer, PlexLinkState, PlexPin, PlexPinState, PlexServerEntry, PlexStatus,
    PlexSyncOverview, PlexSyncReport, PlexUser, Role, SchemaField, SchemaPage, SchemaPlace,
    SchemaSection, SectionKind, ServerStatus, SessionEntry, SettingApply, SettingArea,
    SettingBounds, SettingEntry, SettingIndexEntry, SettingOption, Settings, SettingsSchema,
    SetupRequest, SetupState, SyncDirection, TranscodingStatus, UserInfo, error_code,
};
use spoolframe_admin_api::{
    ArtworkInfo, CatalogItem, CatalogLibrary, CatalogPage, CatalogQuery, CatalogRow, PathsChecked,
};
use spoolframe_admin_api::{
    AudioPick, NextUpBlockEntry, RecentlyPlayedPreferences, SsoLink, SubtitlePick,
    TrackOverrideEntry, TrackPreferences, TrackPreferencesInfo,
};
use spoolframe_admin_api::{AuditEvent, AuditPage, ConnectedApp};
use spoolframe_admin_api::{BackupMade, BackupNudge, KeySavedBy, RecoveryPhrase};
use spoolframe_admin_api::{ConfigReload, UplinkMeasurement};
use spoolframe_admin_api::{InviteCreated, InviteEntry, NewInvite, PortableGrant, ServerLink};
use spoolframe_admin_api::{LookupStatus, MappingStatus};
use spoolframe_admin_api::{
    NewPlaylist, PlaylistChanges, PlaylistDetail, PlaylistEditOp, PlaylistInfo, PlexPlaylistImport,
    ShareableUser,
};
use spoolframe_admin_api::{PlexServerDirection, SourceSharing, SourceSharingChange};
use spoolframe_plex::PlexCatalog;
use spoolframe_plex::check::Scope;
use spoolframe_protocol::EndpointKey;

pub use crate::admin_http::{AddressRanges, CookiePolicy, Origins, TrustedProxies};
use crate::auth::{
    Approval, Auth, Guess, LoginError, PasswordError, ProfileNews, RECENT_SIGN_IN, SessionToken,
    hash_password, hash_pin, pin_digits,
};
use crate::catalog::LiveCatalog;
use crate::config::layers::SettingError;
use crate::config::settings::PLEX_TOKEN;
use crate::config::{FIRST_PLEX_SERVER, PlexConfig};
use crate::device_sign_in::ClaimError;
use crate::libraries::{self, LibraryError};
use crate::network::ServerName;
use crate::oauth::DecideError;
use crate::oidc::{Begun, Identity, Oidc, OidcError, Purpose, ReturnTo};
use crate::passkeys::{CeremonyError, PasskeySignedIn, Passkeys, SignInError};
use crate::plex_accounts::{Link, LinkError, Linking, PlexAccounts};
use crate::plex_sync::{SyncError, WatchSync};
use crate::principal::Principal;
use crate::refusals::{Channel, Kind, Refusal};
use crate::runtime::{ChangeError, RuntimeSettings};
use crate::store::identities::{IdentityError, IdentityRecord};
use crate::store::invites::InviteError;
use crate::store::passkeys::{NewPasskey, PasskeyError, PasskeyRecord, passkey_name};
use crate::store::pins::{DeviceRecord, PinError};
use crate::store::sessions::{ApiSessionUser, SessionBinding, SessionRecord, SignedInWith};
use crate::store::trust::TrustError;
use crate::store::users::{UserError, UserRecord, normalize_username};
use crate::tracks::SubtitleChoice;
use crate::transcode::Transcoding;
use spoolframe_plex::account::{PinState, PlexTv};

#[path = "admin_catalog.rs"]
mod catalog;
#[path = "admin_diagnostics.rs"]
mod diagnostics;
#[path = "admin_federation.rs"]
mod federation;
#[path = "admin_optimized.rs"]
mod optimized;
#[path = "admin_paired.rs"]
mod paired;
#[path = "admin_playlists.rs"]
mod playlists;
#[path = "admin_sharing.rs"]
mod sharing;

pub use catalog::PathChecks;
pub(crate) use playlists::playlists_error;

/// The address the caller is at: its connection's, or behind a trusted
/// proxy the one the proxy forwards for, `None` if the proxy named none
/// ([`TrustedProxies::caller`]).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Peer(pub(crate) Option<IpAddr>);

impl Peer {
    /// What the failure limit counts for this caller besides the username:
    /// its address. A loopback address is shared by everyone who comes
    /// through this machine (the CLI, an SSH tunnel, a proxy), so it names
    /// no one: counting it would let any of them lock all the others out.
    /// So does a trusted proxy that did not say whom it carries.
    fn source(self) -> Option<String> {
        let ip = self.0?.to_canonical();
        (!ip.is_loopback()).then(|| ip.to_string())
    }
}

/// The failure limit's source for the caller.
fn source(ext: &Extensions) -> RpcResult<Option<String>> {
    match ext.get::<Peer>() {
        Some(peer) => Ok(peer.source()),
        None => Err(internal("a request without its peer address")),
    }
}

/// The caller's session token, from the upgrade's Bearer header or the
/// browser's cookie (`crate::admin_http`), if there was one.
#[derive(Debug, Clone)]
pub(crate) struct Bearer(pub(crate) String);

/// The username a sign-in gave, for the refused-request log (finding 46):
/// the method sets it, and the listener reads it once the call is
/// answered. The password beside it is never kept.
#[derive(Debug, Clone, Default)]
pub(crate) struct Attempt(Arc<parking_lot::Mutex<Option<String>>>);

impl Attempt {
    /// Note `username` as the one the caller's sign-in gave.
    fn note(ext: &Extensions, username: &str) {
        if let Some(Attempt(given)) = ext.get::<Attempt>() {
            *given.lock() = Some(crate::refusals::bounded(username));
        }
    }

    fn given(&self) -> Option<String> {
        self.0.lock().clone()
    }
}

/// The web UI's origin as the caller's browser has it open (the socket
/// upgrade's `Origin`, which [`crate::admin_http`] has already checked):
/// where a page that leaves for another site can be sent back to. The CLI
/// sends none.
#[derive(Debug, Clone)]
pub(crate) struct PageOrigin(pub(crate) String);

/// The web UI's page that Plex's sign-in goes on to once it is done: it
/// closes itself, since the page that opened it is the one waiting.
const PLEX_SIGNED_IN: &str = "/auth/plex";

/// Where Plex's sign-in sends the caller's browser back to, if it has one.
fn plex_forward(ext: &Extensions) -> Option<String> {
    ext.get::<PageOrigin>()
        .map(|PageOrigin(origin)| format!("{}{PLEX_SIGNED_IN}", origin.trim_end_matches('/')))
}

/// The one-time code that `setup` needs: printed in the server's log at
/// start while there are no users, so only someone who can read that log
/// (the person installing the server) can claim the first admin.
#[derive(Clone, PartialEq, Eq)]
pub struct SetupCode(String);

impl std::fmt::Debug for SetupCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SetupCode(<redacted>)")
    }
}

/// Says the server has no users yet, where to set it up, and the setup
/// code, in this host's log: never in the OTLP export (PX-09 finding 20).
pub fn log_setup_code(urls: &[String], code: &SetupCode) {
    tracing::warn!(
        target: crate::telemetry::LOCAL_ONLY,
        "no users yet: open the web UI to set up this server, at {} (or register the first \
         admin with `spoolframe-server setup`); the setup code is {code}",
        urls.join(", ")
    );
}

impl std::fmt::Display for SetupCode {
    /// Grouped by four for reading aloud and typing: `K7QD-M2XP-9RTB`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&spoolframe_protocol::invite::display_code(&self.0))
    }
}

impl SetupCode {
    /// A fresh random code (about 59 bits), of an invite code's class
    /// (`invite::CODE_ALPHABET`: no 0/O, 1/I/L or U, nothing to misread).
    pub fn generate() -> Result<Self, crate::files::NoRandomness> {
        Ok(Self(
            crate::invites::InviteCode::generate()?.as_str().to_owned(),
        ))
    }

    /// A code as given; dashes, spaces and case do not matter.
    pub fn new(code: &str) -> Self {
        Self(
            code.chars()
                .filter(|c| !matches!(c, '-' | ' '))
                .map(|c| c.to_ascii_uppercase())
                .collect(),
        )
    }

    /// Compared through hashes, so the time taken says nothing about how
    /// much of a guess was right.
    fn matches(&self, given: &str) -> bool {
        blake3::hash(self.0.as_bytes()) == blake3::hash(Self::new(given).0.as_bytes())
    }
}

/// What `serverStatus` reports. The endpoint starts after the admin API,
/// so its key is filled in when it is known.
#[derive(Debug)]
pub struct StatusSource {
    /// A live setting (P3-10): read at each call.
    pub name: ServerName,
    /// Known from the start: it is read before anything listens (PX-14).
    pub server_id: spoolframe_protocol::ServerId,
    pub transcoding: Arc<Transcoding>,
    /// The conversions, for the encode budget's use.
    jobs: Option<Arc<crate::encode::job::Jobs>>,
    /// Whether the endpoint announces itself on the LAN.
    pub mdns: bool,
    endpoint_id: OnceLock<EndpointKey>,
    addresses: OnceLock<Vec<String>>,
    /// What a signed-in device is told (PX-12), once the endpoint is up.
    told: OnceLock<crate::announce::Told>,
    /// The subtitles, whose languages read as text follow `subtitles.ocr`
    /// as it changes: none in `never`.
    subtitles: Option<Arc<crate::subtitles::Subtitles>>,
    web_urls: OnceLock<Vec<String>>,
    /// The experimental features on (PX-49), fixed at start as the
    /// settings that turn them on need a restart.
    experimental: Vec<&'static str>,
    /// What `/.well-known/spoolframe` answers.
    lookup_document: LookupDocument,
    /// How the media tools are confined, as found at start.
    media_sandbox: Option<Arc<crate::media_sandbox::SandboxState>>,
}

/// What `/.well-known/spoolframe` answers (`network.publish_lookup`,
/// `network.publish_lookup_private`), given `admin.public_url`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LookupDocument {
    /// 404, as without `admin.public_url`.
    Off,
    /// The document, with the public addresses only.
    #[default]
    Public,
    /// The document, with every address a signed-in device is told but
    /// loopback: the home and VPN networks' too.
    WithPrivate,
}

impl LookupDocument {
    /// Whether the document lists `ip`.
    pub fn lists(self, ip: std::net::IpAddr) -> bool {
        match self {
            LookupDocument::Off => false,
            LookupDocument::Public => crate::wan::not_public(ip).is_none(),
            LookupDocument::WithPrivate => {
                let ip = ip.to_canonical();
                !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast()
            }
        }
    }
}

/// The default of `previews.workers` on this machine, as the settings page
/// shows it.
fn preview_workers_default() -> spoolframe_admin_api::DefaultWorkers {
    use crate::previews::workers::{Counted, default_workers};
    let default = default_workers();
    spoolframe_admin_api::DefaultWorkers {
        count: u32::try_from(default.count).unwrap_or(u32::MAX),
        counted: match default.counted {
            Counted::PhysicalCores => spoolframe_admin_api::CoreCount::PhysicalCores,
            Counted::AvailableCpus => spoolframe_admin_api::CoreCount::AvailableCpus,
            Counted::LogicalCpus => spoolframe_admin_api::CoreCount::LogicalCpus,
        },
    }
}

impl StatusSource {
    pub fn new(
        name: ServerName,
        server_id: spoolframe_protocol::ServerId,
        transcoding: Arc<Transcoding>,
    ) -> Self {
        Self {
            name,
            server_id,
            transcoding,
            jobs: None,
            mdns: false,
            endpoint_id: OnceLock::new(),
            addresses: OnceLock::new(),
            told: OnceLock::new(),
            subtitles: None,
            web_urls: OnceLock::new(),
            experimental: Vec::new(),
            lookup_document: LookupDocument::default(),
            media_sandbox: None,
        }
    }

    /// How the media tools are confined, as found at start.
    pub fn with_media_sandbox(mut self, state: Arc<crate::media_sandbox::SandboxState>) -> Self {
        self.media_sandbox = Some(state);
        self
    }

    /// What `/.well-known/spoolframe` answers.
    pub fn with_lookup_document(mut self, document: LookupDocument) -> Self {
        self.lookup_document = document;
        self
    }

    /// The experimental features on, as the client protocol's `Hello`
    /// gets them ([`crate::protocol_info::experimental_on`]).
    pub fn with_experimental(mut self, on: Vec<&'static str>) -> Self {
        self.experimental = on;
        self
    }

    /// The client protocol's version and the experimental features on.
    pub fn protocol(&self) -> crate::protocol_info::ProtocolInfo {
        crate::protocol_info::ProtocolInfo::new(self.experimental.clone())
    }

    pub fn with_jobs(mut self, jobs: Arc<crate::encode::job::Jobs>) -> Self {
        self.jobs = Some(jobs);
        self
    }

    /// The languages read as text are `subtitles`' as they are now.
    pub fn with_subtitles(mut self, subtitles: Arc<crate::subtitles::Subtitles>) -> Self {
        self.subtitles = Some(subtitles);
        self
    }

    /// The languages subtitles are read as text in now: none while
    /// `subtitles.ocr` is `never`.
    pub fn ocr_languages(&self) -> Vec<String> {
        match &self.subtitles {
            Some(subtitles) => subtitles.ocr().languages().iter().cloned().collect(),
            None => Vec::new(),
        }
    }

    /// Where the web UI answers, once the listener is up.
    pub fn set_web_urls(&self, urls: Vec<String>) {
        let _ = self.web_urls.set(urls);
    }

    pub fn with_mdns(mut self, mdns: bool) -> Self {
        self.mdns = mdns;
        self
    }

    pub fn set_endpoint_id(&self, id: EndpointKey) {
        let _ = self.endpoint_id.set(id);
    }

    /// Where the endpoint listens, once it does.
    pub fn set_addresses(&self, addresses: Vec<String>) {
        let _ = self.addresses.set(addresses);
    }

    /// What a signed-in device is told, once the endpoint is up.
    pub fn set_told(&self, told: crate::announce::Told) {
        let _ = self.told.set(told);
    }

    /// What an invite link says of this server (P6-01): its key, its name,
    /// the addresses a signed-in device is told (`network.announce` and
    /// `network.wan`) and its relays; `None` until the endpoint is up.
    /// It reads the interfaces, off the async threads.
    pub(crate) async fn invite(&self) -> Option<spoolframe_protocol::invite::Invite> {
        let server = *self.endpoint_id.get()?;
        Some(crate::invites::server_link(server, self.name.get(), self.told.get().cloned()).await)
    }

    /// The endpoint key's fingerprint (P1-21), once the endpoint is up.
    fn fingerprint(&self) -> Option<String> {
        self.endpoint_id.get().map(EndpointKey::fingerprint)
    }

    /// The pkarr server the server publishes at, as devices are told it.
    fn pkarr(&self) -> Option<String> {
        self.told.get().and_then(|told| told.lookup())
    }

    /// What this server's DNS discovery record says (RFC-003): its key and
    /// the pkarr server it publishes at. `None` while the endpoint is
    /// starting.
    fn descriptor(&self) -> Option<spoolframe_protocol::dns_record::ConnectionDescriptor> {
        let endpoint = *self.endpoint_id.get()?;
        Some(descriptor(endpoint, self.pkarr()))
    }

    fn status(&self) -> ServerStatus {
        let detected = self.transcoding.detected();
        let protocol = self.protocol();
        let names = |list: &[&str]| list.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        let encoders = detected.encoders.clone();
        let budget_now = self.jobs.as_ref().map(|jobs| jobs.budget());
        let limits = self.jobs.as_ref().map(|jobs| jobs.limits());
        // Read once, so the record shows the same key and pkarr server as
        // the fields beside it.
        let endpoint_id = self.endpoint_id.get().copied();
        let pkarr = self.pkarr();
        // The `_spoolframe` TXT record's value for this server (RFC-003).
        let dns_record =
            endpoint_id.map(|endpoint| descriptor(endpoint, pkarr.clone()).zone_value());
        ServerStatus {
            name: self.name.get(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            revision: revision(BUILD_REVISION),
            endpoint_id: endpoint_id.map(String::from),
            fingerprint: self.fingerprint(),
            pkarr,
            dns_record,
            server_id: self.server_id.to_string(),
            transcoding: TranscodingStatus {
                video_encoders: encoders.video.iter().map(|e| e.name.clone()).collect(),
                audio_encoders: encoders.audio.iter().map(|e| e.name.clone()).collect(),
                hardware_decoders: encoders
                    .hardware_decoders
                    .iter()
                    .map(|d| d.label())
                    .collect(),
                gpu_filters: self.jobs.as_ref().is_some_and(|j| j.limits().gpu_filters),
                gpu_tonemap: encoders.gpu_tonemap,
                gpu_overlay: encoders.gpu_overlay,
                gpu_tone_maps: crate::playback_debug::gpu_tone_maps(&encoders),
                gpus: crate::gpu_status::cards(
                    &detected,
                    self.transcoding.entries(),
                    &budget_now
                        .as_ref()
                        .map(|now| now.gpu_jobs_by_card.clone())
                        .unwrap_or_default(),
                    budget_now.as_ref().map_or(0, |now| now.max_gpu_jobs),
                    &self
                        .jobs
                        .as_ref()
                        .map(|jobs| jobs.quarantined())
                        .unwrap_or_default(),
                ),
                other_gpus: crate::gpu_status::others(&detected),
                gpu_notes: detected.notes.clone(),
                // With no conversions here, nothing goes anywhere.
                routes: match &limits {
                    Some(limits) => {
                        crate::gpu_status::routes(&detected, limits.gpu_filters, limits.tone_map)
                    }
                    None => Vec::new(),
                },
                picks: match &limits {
                    Some(limits) => crate::gpu_status::picks(&detected, &limits.video_codecs),
                    None => Vec::new(),
                },
                budget: self.jobs.as_ref().map(|jobs| {
                    let now = jobs.budget();
                    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
                    spoolframe_admin_api::EncodeBudget {
                        used_quarters: now.used.get(),
                        max_quarters: now.max.get(),
                        remuxes: count(now.remuxes),
                        max_remux: count(now.max_remux),
                        gpu_jobs: count(now.gpu_jobs),
                        // Every card's own limit together (PGPU-05); the
                        // setting itself with no GPU detected.
                        max_gpu_jobs: count(if detected.gpus.is_empty() {
                            now.max_gpu_jobs
                        } else {
                            detected
                                .gpus
                                .iter()
                                .map(|g| g.max_jobs.unwrap_or(now.max_gpu_jobs))
                                .sum()
                        }),
                    }
                }),
            },
            mdns: self.mdns,
            addresses: self.addresses.get().cloned().unwrap_or_default(),
            told_addresses: self.told.get().map_or_else(Vec::new, |told| {
                told.addrs().iter().map(ToString::to_string).collect()
            }),
            wan: self
                .told
                .get()
                .is_some_and(|told| told.public().configured()),
            public_addresses: self.told.get().map_or_else(Vec::new, |told| {
                told.public()
                    .addrs()
                    .into_iter()
                    .map(|found| spoolframe_admin_api::PublicAddress {
                        address: found.addr.to_string(),
                        source: match found.source {
                            crate::wan::Source::Static => {
                                spoolframe_admin_api::AddressSource::Static
                            }
                            crate::wan::Source::MappedPort => {
                                spoolframe_admin_api::AddressSource::MappedPort
                            }
                            crate::wan::Source::Lookup => {
                                spoolframe_admin_api::AddressSource::Lookup
                            }
                        },
                    })
                    .collect()
            }),
            public_notes: self
                .told
                .get()
                .map_or_else(Vec::new, |told| told.public().notes()),
            wan_mapping: mapping_status(
                self.told
                    .get()
                    .and_then(|told| told.public().mapping())
                    .as_ref(),
            ),
            wan_lookup: self.told.get().map_or(LookupStatus::NotUsed, |told| {
                lookup_status(told.public().lookup())
            }),
            ocr_languages: self.ocr_languages(),
            web_urls: self.web_urls.get().cloned().unwrap_or_default(),
            preview_workers_default: preview_workers_default(),
            protocol_version: protocol.version,
            features: names(&protocol.features),
            experimental_features: names(&protocol.experimental),
            // Said by `server_status`, which reads whether the key is saved.
            secret_sealing: None,
            // The decoder's check, when the start skipped it, as it ended
            // since.
            media_sandbox: self.media_sandbox.as_ref().map(|state| {
                state.report(
                    self.subtitles
                        .as_ref()
                        .and_then(|subtitles| subtitles.decoder_checked()),
                )
            }),
        }
    }
}

/// The router's answer about the mapped port as the admin API says it.
fn mapping_status(mapping: Option<&(u16, crate::wan::Mapping)>) -> MappingStatus {
    use crate::wan::Mapping;
    match mapping {
        None => MappingStatus::NotUsed,
        Some((_, Mapping::Asking)) => MappingStatus::Asking,
        Some((port, Mapping::Granted(external))) => MappingStatus::Granted {
            local_port: *port,
            external: external.to_string(),
        },
        Some((_, Mapping::Refused(reason))) => MappingStatus::Refused {
            reason: reason.clone(),
        },
    }
}

/// The public IP lookup as the admin API says it.
/// The record for `endpoint` and `pkarr`: the one writer of it, for the
/// status and `dnsRecord` alike.
fn descriptor(
    endpoint: EndpointKey,
    pkarr: Option<String>,
) -> spoolframe_protocol::dns_record::ConnectionDescriptor {
    spoolframe_protocol::dns_record::ConnectionDescriptor { endpoint, pkarr }
}

fn lookup_status(lookup: crate::wan::LookupState) -> LookupStatus {
    use crate::wan::LookupState;
    match lookup {
        LookupState::NotUsed => LookupStatus::NotUsed,
        LookupState::NotNeeded => LookupStatus::NotNeeded,
        LookupState::Asking => LookupStatus::Asking,
        LookupState::Found { ip, via, at } => LookupStatus::Found {
            ip: ip.to_string(),
            via: via.name().to_owned(),
            at: at
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        },
        LookupState::Failed { error, retrying } => LookupStatus::Failed { error, retrying },
    }
}

/// What the admin API acts on.
pub struct Admin {
    pub auth: Auth,
    /// The code `setup` accepts; `None` when the server had users at start.
    pub setup_code: Option<SetupCode>,
    pub status: Arc<StatusSource>,
    /// Each linked user's watch sync (PX-04, P3-12); `None` in tests
    /// without.
    pub plex_sync: Option<Arc<WatchSync>>,
    /// Each user's Plex link (P3-12); `None` in tests without.
    pub accounts: Option<Arc<PlexAccounts>>,
    /// For `plexStatus` and `plexCheckPaths`: the catalog the server
    /// serves from, without Plex until it is set up.
    pub plex: Arc<LiveCatalog>,
    /// The relying party passkeys are bound to (P3-05).
    pub passkeys: Arc<Passkeys>,
    /// How the browser's session cookie is sent (`admin.insecure_cookies`).
    pub cookies: CookiePolicy,
    /// The settings changed at run time (P3-10); `None` in tests without.
    pub settings: Option<Arc<RuntimeSettings>>,
    /// What the setup wizard reaches beyond the server.
    pub wizard: Wizard,
    /// Single sign-on (P3-04): the providers, and the flows in progress.
    pub oidc: Arc<Oidc>,
    /// Each user's watch state, for an item as a client of the caller's
    /// gets it (P3-16); `None` in tests without.
    pub watch: Option<Arc<crate::watch::Watch>>,
    /// Artwork, resized, for the catalog pages' thumbnails (P3-16);
    /// `None` in tests without, which get the catalog's own images.
    pub artwork: Option<Arc<crate::artwork::ArtworkCache>>,
    /// What `GET /metrics` answers (P3-14); `None` in tests without, where
    /// it is not found.
    pub metrics: Option<Arc<crate::metrics::Metrics>>,
    /// The last log lines (P3-14); `None` in tests without.
    pub logs: Option<Arc<crate::logs::LogRing>>,
    /// The OTLP export (P3-14), for its status; `None` in tests without.
    pub telemetry: Option<Arc<crate::telemetry::Telemetry>>,
    /// What plays, for playback debug (P3-15); `None` in tests without,
    /// where its methods are `NOT_CONFIGURED`.
    pub playback: Option<Arc<crate::playback_debug::PlaybackDebug>>,
    /// Whether MCP and its OAuth endpoints answer (`mcp.enabled`, PX-42).
    pub mcp: crate::oauth::McpSwitch,
    /// What MCP's library and playlist tools read (PX-42); `None` in
    /// tests without, where those tools say so.
    pub library: Option<crate::mcp::Library>,
    /// The optimized copies (PX-37), for Server › Optimized and on-demand
    /// requests: the pool, which always runs; `None` in tests without,
    /// where its methods are `NOT_CONFIGURED`.
    pub optimized: Option<Arc<crate::optimized::Pool>>,
    /// Federation (P8-01), while `experimental.federation` is on: the
    /// `federation_*` methods, and `federation` invites. `None` otherwise,
    /// where those methods are `NOT_CONFIGURED`.
    pub federation: Option<Arc<crate::federation::Federation>>,
    /// The downloads (PX-38): a user deleted lets go of theirs. `None` in
    /// tests without, where the store's rows go and nothing else.
    pub downloads: Option<Arc<crate::downloads::Downloads>>,
    /// Who each source is shared with (P9-12); `None` in tests without,
    /// where the sharing methods are `NOT_CONFIGURED`.
    pub sharing: Option<Arc<crate::sharing::Sharing>>,
    /// Backups made in the web UI (RFC-012), and the state directory the
    /// recovery phrase is read from; `None` in tests without, where their
    /// methods are `NOT_CONFIGURED`.
    pub backups: Option<Arc<crate::backup::Backups>>,
}

/// What the setup wizard reaches beyond the server (P3-10): plex.tv for
/// Sign in with Plex, the LAN for Plex's discovery, and the mount points
/// suggested path mappings are looked for in. Stand-ins in tests.
#[derive(Debug, Clone)]
pub struct Wizard {
    pub plex_tv: url::Url,
    pub plex_app: url::Url,
    pub gdm: Vec<SocketAddr>,
    /// `None`: [`spoolframe_plex::paths::usual_bases`].
    pub path_bases: Option<Vec<std::path::PathBuf>>,
    /// The router, the IP lookup and the host's interfaces, for trying
    /// `network.wan` before it is chosen (P6-02).
    pub wan: crate::wan::Finders,
}

impl Default for Wizard {
    fn default() -> Self {
        Self {
            plex_tv: spoolframe_plex::account::PLEX_TV
                .parse()
                .expect("a fixed URL"),
            plex_app: spoolframe_plex::account::PLEX_APP
                .parse()
                .expect("a fixed URL"),
            gdm: spoolframe_plex::gdm::TARGETS.to_vec(),
            path_bases: None,
            wan: crate::wan::Finders::system(),
        }
    }
}

impl Wizard {
    /// Where plex.tv is, for each user's Plex link (P3-12) as for the
    /// wizard's.
    pub fn plex_site(&self) -> crate::plex_accounts::PlexSite {
        crate::plex_accounts::PlexSite {
            api: self.plex_tv.clone(),
            app: self.plex_app.clone(),
        }
    }
}

/// Where a browser can open the web UI on a listener bound to `listen`:
/// that address, or for a wildcard every address of this host's
/// (link-local IPv6 left out: it needs a zone a URL cannot carry), the
/// LAN's first and loopback last. What the log prints at start.
pub fn web_urls(listen: SocketAddr) -> Vec<String> {
    urls(listen, &host_addresses())
}

fn urls(listen: SocketAddr, host: &[IpAddr]) -> Vec<String> {
    let addresses: Vec<IpAddr> = match listen.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => {
            host.iter().copied().filter(IpAddr::is_ipv4).collect()
        }
        IpAddr::V6(ip) if ip.is_unspecified() => host.to_vec(),
        ip => vec![ip],
    };
    let mut addresses: Vec<IpAddr> = addresses
        .into_iter()
        .filter(|ip| match ip {
            IpAddr::V6(v6) => !v6.is_unicast_link_local(),
            IpAddr::V4(_) => true,
        })
        .collect();
    addresses.sort_by_key(|ip| (ip.is_loopback(), ip.is_ipv6()));
    addresses.dedup();
    addresses
        .into_iter()
        .map(|ip| format!("http://{}/", SocketAddr::new(ip, listen.port())))
        .collect()
}

/// This host's interface addresses, of the interfaces that are up.
fn host_addresses() -> Vec<IpAddr> {
    crate::announce::interfaces()
        .into_iter()
        .flat_map(|i| i.addrs)
        .collect()
}

/// Start the admin API on `listen`. Browsers are let in from `origins`;
/// `proxies` are believed about whom they carry.
pub async fn serve(
    listen: SocketAddr,
    admin: Admin,
    origins: Origins,
    proxies: TrustedProxies,
) -> std::io::Result<(SocketAddr, ServerHandle)> {
    // Live sessions are counted from the store the API signs in with.
    if let Some(metrics) = &admin.metrics {
        metrics.observe_store(admin.auth.store().clone());
    }
    // The last check is read from the state directory on the blocking pool.
    let checks = Arc::new(match admin.settings.as_ref() {
        Some(settings) => {
            let dir = settings.state_dir().to_owned();
            crate::files::run_blocking(move || PathChecks::kept_in(&dir)).await
        }
        None => PathChecks::default(),
    });
    let api = AdminApi {
        oauth: Arc::new(crate::oauth::OAuth::new(
            admin.auth.store().clone(),
            admin.mcp.clone(),
        )),
        auth: admin.auth,
        setup_code: admin.setup_code,
        status: admin.status,
        plex_sync: admin.plex_sync,
        accounts: admin.accounts,
        plex: admin.plex,
        passkeys: admin.passkeys,
        cookies: admin.cookies,
        settings: admin.settings,
        wizard: admin.wizard,
        oidc: admin.oidc,
        watch: admin.watch,
        artwork: admin.artwork,
        metrics: admin.metrics,
        logs: admin.logs,
        telemetry: admin.telemetry,
        playback: admin.playback,
        mcp: admin.mcp,
        library: admin.library,
        optimized: admin.optimized,
        federation: admin.federation,
        downloads: admin.downloads,
        sharing: admin.sharing,
        backups: admin.backups,
        optimized_titles: Arc::default(),
        checks,
        pins: Arc::default(),
        signed_in: Arc::default(),
        public_url: origins.public_url().map(str::to_owned),
    };
    let methods = methods(&api);
    crate::admin_http::serve(listen, api, methods, origins, proxies).await
}

/// Every namespace's methods, over `api`.
fn methods(api: &AdminApi) -> jsonrpsee::Methods {
    let mut methods = AdminApiServer::into_rpc(api.clone());
    methods
        .merge(MeApiServer::into_rpc(api.clone()))
        .expect("the me and admin namespaces never share a name");
    methods
        .merge(spoolframe_admin_api::FederationApiServer::into_rpc(
            api.clone(),
        ))
        .expect("the federation namespace shares no name");
    methods.into()
}

#[derive(Clone)]
pub(crate) struct AdminApi {
    auth: Auth,
    setup_code: Option<SetupCode>,
    status: Arc<StatusSource>,
    plex_sync: Option<Arc<WatchSync>>,
    accounts: Option<Arc<PlexAccounts>>,
    plex: Arc<LiveCatalog>,
    passkeys: Arc<Passkeys>,
    cookies: CookiePolicy,
    settings: Option<Arc<RuntimeSettings>>,
    wizard: Wizard,
    oidc: Arc<Oidc>,
    watch: Option<Arc<crate::watch::Watch>>,
    artwork: Option<Arc<crate::artwork::ArtworkCache>>,
    metrics: Option<Arc<crate::metrics::Metrics>>,
    logs: Option<Arc<crate::logs::LogRing>>,
    telemetry: Option<Arc<crate::telemetry::Telemetry>>,
    playback: Option<Arc<crate::playback_debug::PlaybackDebug>>,
    /// The OAuth authorization server MCP clients sign in through (PX-42).
    oauth: Arc<crate::oauth::OAuth>,
    mcp: crate::oauth::McpSwitch,
    library: Option<crate::mcp::Library>,
    optimized: Option<Arc<crate::optimized::Pool>>,
    federation: Option<Arc<crate::federation::Federation>>,
    downloads: Option<Arc<crate::downloads::Downloads>>,
    sharing: Option<Arc<crate::sharing::Sharing>>,
    backups: Option<Arc<crate::backup::Backups>>,
    /// The optimized copies' items as the catalog named them, by media
    /// id: only those still in the pool (PX-37).
    optimized_titles: Arc<parking_lot::Mutex<optimized::Titles>>,
    /// Each library's last path check (P3-16).
    checks: Arc<PathChecks>,
    /// The plex.tv PINs this server began, so a check is only of those.
    pins: Arc<parking_lot::Mutex<std::collections::HashSet<u64>>>,
    /// The account token the last Sign in with Plex got, whose, and when:
    /// whose servers the wizard offers before anyone has linked an
    /// account, and what a token row's Sign in with Plex takes. In memory
    /// only, for the admin who signed in alone, for [`SIGN_IN_KEPT`]
    /// (review of P9-12): another admin never mints a token from it.
    signed_in: Arc<parking_lot::Mutex<Option<SignedIn>>>,
    /// Where browsers reach the web UI (`admin.public_url`), if anywhere.
    public_url: Option<String>,
}

/// `text` as a show's id: `INVALID_INPUT` for anything else.
fn show_id(text: &str) -> RpcResult<spoolframe_types::MediaId> {
    let id = playlists::item_id(text)?;
    if !id.is_show() {
        return Err(error(
            error_code::INVALID_INPUT,
            format!("{text} is not a show"),
        ));
    }
    Ok(id)
}

fn error(code: i32, message: impl Into<String>) -> ErrorObjectOwned {
    ErrorObjectOwned::owned::<()>(code, message.into(), None)
}

fn internal(e: impl std::fmt::Display) -> ErrorObjectOwned {
    tracing::error!(error = %e, "admin API");
    error(
        jsonrpsee::types::error::INTERNAL_ERROR_CODE,
        "internal error",
    )
}

/// An error of a module below the admin API, as the API answers it.
///
/// A trait of the admin's own rather than `From`: neither these errors nor
/// jsonrpsee's `ErrorObjectOwned` belong to the admin, and once the modules
/// that own the errors are crates of their own (RFC-016), `From` between
/// them would be an orphan impl. So each `?` on one says `.map_err(IntoRpc::into_rpc)`.
pub(crate) trait IntoRpc {
    fn into_rpc(self) -> ErrorObjectOwned;
}

impl IntoRpc for LoginError {
    fn into_rpc(self) -> ErrorObjectOwned {
        match self {
            LoginError::InvalidCredentials => {
                error(error_code::INVALID_CREDENTIALS, "invalid credentials")
            }
            LoginError::RateLimited { retry_after } => ErrorObjectOwned::owned(
                error_code::RATE_LIMITED,
                "too many failed logins",
                Some(json!({ "retryAfterMs": retry_after.as_millis() as u64 })),
            ),
            LoginError::Internal(e) => internal(e),
        }
    }
}

impl IntoRpc for InviteError {
    fn into_rpc(self) -> ErrorObjectOwned {
        match self {
            InviteError::NotYet(_) => error(error_code::INVALID_INPUT, self.to_string()),
            InviteError::NoSuchInvite(_) => error(error_code::NO_SUCH_INVITE, self.to_string()),
            InviteError::Store(e) => internal(e),
        }
    }
}

/// A kept invite as the admin API shows it.
fn invite_entry(record: crate::store::invites::InviteRecord) -> InviteEntry {
    InviteEntry {
        id: record.id.into_string(),
        kind: record.kind.into(),
        note: record.note,
        role: record.role,
        uses: record.uses,
        uses_left: record.uses_left,
        expires_at: record.expires_at,
        created_by: record.created_by,
        created_at: record.created_at,
    }
}

impl IntoRpc for UserError {
    fn into_rpc(self) -> ErrorObjectOwned {
        match &self {
            UserError::Exists(_) => error(error_code::USER_EXISTS, self.to_string()),
            UserError::NoSuchUser(_) => error(error_code::NO_SUCH_USER, self.to_string()),
            UserError::InvalidUsername(_) | UserError::InvalidDisplayName => {
                error(error_code::INVALID_INPUT, self.to_string())
            }
            UserError::AlreadySetUp => error(error_code::ALREADY_SET_UP, self.to_string()),
            UserError::LastAdmin(_) | UserError::LastPasswordAdmin(_) => {
                error(error_code::LAST_ADMIN, self.to_string())
            }
            UserError::LastSignInMethod(_) => {
                error(error_code::LAST_SIGN_IN_METHOD, self.to_string())
            }
            UserError::NoPassword(_) => error(error_code::INVALID_INPUT, self.to_string()),
            UserError::Store(_) => internal(self),
        }
    }
}

impl IntoRpc for PasswordError {
    fn into_rpc(self) -> ErrorObjectOwned {
        match self {
            PasswordError::TooShort => error(error_code::INVALID_INPUT, self.to_string()),
            PasswordError::Hash(_) => internal(self),
        }
    }
}

impl IntoRpc for PasskeyError {
    fn into_rpc(self) -> ErrorObjectOwned {
        match &self {
            PasskeyError::NoSuchPasskey => error(error_code::NO_SUCH_PASSKEY, self.to_string()),
            PasskeyError::Exists | PasskeyError::InvalidName => {
                error(error_code::INVALID_INPUT, self.to_string())
            }
            PasskeyError::LastSignInMethod => {
                error(error_code::LAST_SIGN_IN_METHOD, self.to_string())
            }
            PasskeyError::Store(_) => internal(self),
        }
    }
}

impl IntoRpc for SignInError {
    fn into_rpc(self) -> ErrorObjectOwned {
        match self {
            SignInError::Refused => error(error_code::PASSKEY_REFUSED, self.to_string()),
            SignInError::RateLimited { retry_after } => {
                LoginError::RateLimited { retry_after }.into_rpc()
            }
            SignInError::Unavailable(why) => error(error_code::NOT_CONFIGURED, why),
            SignInError::Internal(e) => internal(e),
        }
    }
}

impl IntoRpc for CeremonyError {
    fn into_rpc(self) -> ErrorObjectOwned {
        match self {
            CeremonyError::Unavailable(why) => error(error_code::NOT_CONFIGURED, why),
            CeremonyError::NoCeremony | CeremonyError::Refused(_) => {
                error(error_code::INVALID_INPUT, self.to_string())
            }
            CeremonyError::Passkey(e) => e.into_rpc(),
            CeremonyError::Internal(e) => internal(e),
        }
    }
}

/// Record in `store`'s audit list what `actor` did in the web UI. A
/// failure to record is logged: what was done stands.
async fn audit_web_in(
    store: &crate::store::Store,
    actor: crate::store::users::LocalUserId,
    action: &str,
    target: Option<&str>,
    outcome: &str,
) {
    let actor = actor.to_string();
    let event = crate::store::audit::NewAuditEvent {
        actor: &actor,
        client: "web",
        action,
        target,
        outcome,
    };
    if let Err(e) = store.record_audit(event).await {
        tracing::error!(error = %e, action, "cannot record in the audit list");
    }
}

/// What a backup's download, once sent in full, records: no more of the
/// admin API than that.
pub(crate) struct BackupDownloaded {
    store: crate::store::Store,
    backups: Arc<crate::backup::Backups>,
    /// The identity key the backup holds.
    endpoint_id: Option<spoolframe_protocol::EndpointKey>,
    user: crate::store::users::LocalUserId,
    file_name: String,
}

impl BackupDownloaded {
    /// The download sent in full: it is in the audit list. The key does
    /// not count as saved yet: the browser may not have kept the file (a
    /// Save dialog cancelled), and the link works once. The admin says
    /// so, `backupSaved`, which counts the key this backup holds.
    pub(crate) async fn record(self) {
        if let Some(key) = self.endpoint_id {
            self.backups.downloaded(&self.user.to_string(), key);
        }
        audit_web_in(
            &self.store,
            self.user,
            "backup.download",
            Some(&self.file_name),
            "ok",
        )
        .await;
    }
}

impl AdminApi {
    /// What a signed-out page shows and says: the server's name, and the
    /// public URL to send a browser to when its own address cannot keep
    /// the session cookie (plain HTTP on a real host).
    /// The document at `/.well-known/spoolframe`, for a device that has
    /// only this server's address: what an invite link says of it, with
    /// no code, with the addresses `network.publish_lookup_private` lets
    /// it list. `Err(false)` without `admin.public_url`, or with
    /// `network.publish_lookup` off, where the server is not meant to be
    /// found from outside; `Err(true)` while the
    /// endpoint is starting.
    pub(crate) async fn server_document(
        &self,
    ) -> Result<spoolframe_protocol::well_known::ServerDocument, bool> {
        let listed = self.status.lookup_document;
        if self.public_url.is_none() || listed == LookupDocument::Off {
            return Err(false);
        }
        let mut invite = self.status.invite().await.ok_or(true)?;
        // Never the home network's layout, unless the operator said so.
        invite.addrs.retain(|addr| listed.lists(addr.ip()));
        Ok(spoolframe_protocol::well_known::ServerDocument::of(&invite))
    }

    pub(crate) fn site(&self) -> serde_json::Value {
        json!({
            "name": self.status.name.get(),
            "publicUrl": self.public_url,
            "insecureCookies": self.cookies.insecure(),
            "sso": self.oidc.names(),
        })
    }

    /// The OAuth authorization server MCP clients sign in through
    /// (PX-42).
    pub(crate) fn oauth(&self) -> &crate::oauth::OAuth {
        &self.oauth
    }

    // What an admin does, by the admin API or by MCP's admin tools
    // (PX-42): the caller is checked by each, these act.

    /// Every user.
    pub(crate) async fn users(&self) -> RpcResult<Vec<UserInfo>> {
        Ok(self
            .auth
            .store()
            .list_users()
            .await
            .map_err(IntoRpc::into_rpc)?
            .into_iter()
            .map(|u| self.info(u))
            .collect())
    }

    /// Disable `username`: every session of theirs ends. How many.
    pub(crate) async fn disable(&self, username: &str) -> RpcResult<u64> {
        let user = self.record(username).await?;
        let told = self.auth.profile_ticket(user.id);
        let revoked = self
            .auth
            .store()
            .disable_user(username)
            .await
            .map_err(IntoRpc::into_rpc)?;
        told.tell(ProfileNews::Removed {
            user: user.id,
            device: None,
            except: None,
        });
        tracing::info!(%username, revoked, "user disabled");
        Ok(revoked)
    }

    /// `username`'s live sessions; `current` is the caller's own, if it
    /// is one of them (a token hash).
    pub(crate) async fn sessions_of(
        &self,
        username: &str,
        current: &str,
    ) -> RpcResult<Vec<SessionEntry>> {
        let user = self.record(username).await?;
        let sessions = self
            .auth
            .store()
            .list_sessions(user.id)
            .await
            .map_err(internal)?;
        Ok(sessions
            .into_iter()
            .map(|s| session_entry(s, current))
            .collect())
    }

    /// End `username`'s session `id` (as `sessions_of` names it).
    pub(crate) async fn end_session_of(&self, username: &str, id: &str) -> RpcResult<()> {
        let user = self.record(username).await?;
        let sessions = self
            .auth
            .store()
            .list_sessions(user.id)
            .await
            .map_err(internal)?;
        let Some(session) = sessions
            .into_iter()
            .find(|s| session_id(&s.token_hash) == id)
        else {
            return Err(error(error_code::NO_SUCH_SESSION, "no such session"));
        };
        self.auth
            .store()
            .revoke_session(&session.token_hash)
            .await
            .map_err(internal)?;
        tracing::info!(%username, "session revoked by an admin");
        Ok(())
    }

    /// A page of the server's last log lines.
    pub(crate) fn log_page(&self, query: &LogQuery) -> RpcResult<LogPage> {
        match &self.logs {
            Some(ring) => Ok(ring.page(query)),
            None => Err(error(
                error_code::NOT_CONFIGURED,
                "this server keeps no log lines",
            )),
        }
    }

    /// The playbacks open now, and those that ended in the last hour.
    pub(crate) fn playback_list(&self) -> RpcResult<spoolframe_admin_api::PlaybackList> {
        Ok(self.playback_debug()?.list())
    }

    /// Stop playback `id`.
    pub(crate) fn stop_playback(&self, id: &str) -> RpcResult<()> {
        if self.playback_debug()?.stop(id) {
            Ok(())
        } else {
            Err(no_such_playback(id))
        }
    }

    /// The client protocol's version and the experimental features on, as
    /// MCP's server info says them.
    pub(crate) fn protocol(&self) -> crate::protocol_info::ProtocolInfo {
        self.status.protocol()
    }

    /// What MCP's library tools read, if this server has it.
    pub(crate) fn mcp_library(&self) -> Option<&crate::mcp::Library> {
        self.library.as_ref()
    }

    /// Whether MCP and its OAuth endpoints answer now (`mcp.enabled`).
    pub(crate) fn mcp_on(&self) -> bool {
        self.mcp.on()
    }

    /// Where browsers reach the web UI (`admin.public_url`), if anywhere.
    pub(crate) fn public_url(&self) -> Option<&str> {
        self.public_url.as_deref()
    }

    /// The waiting authorization request `id`, as consent shows it to the
    /// caller: `admin` is offered only if they are one.
    pub(crate) async fn oauth_pending(
        &self,
        ext: &Extensions,
        id: &str,
    ) -> RpcResult<crate::oauth::PendingView> {
        let (_, user) = self.caller(ext).await?;
        self.oauth.pending(id, user.role.is_admin()).ok_or_else(|| {
            error(
                error_code::INVALID_INPUT,
                DecideError::NoSuchRequest.to_string(),
            )
        })
    }

    /// Disconnect `grant` at `by`'s word: its tokens stop now. Kept in
    /// the audit list.
    async fn revoke_app(
        &self,
        by: &ApiSessionUser,
        grant: crate::store::oauth::GrantRecord,
    ) -> RpcResult<()> {
        self.auth
            .store()
            .revoke_oauth_grant(&grant.id)
            .await
            .map_err(internal)?;
        tracing::info!(
            client = %grant.client_name,
            user = %grant.username,
            by = %by.user,
            "a connected app was revoked"
        );
        let target = format!("{} ({})", grant.client_name, grant.username);
        self.audit_web(by.user, "app.revoke", &target).await;
        Ok(())
    }

    /// Record in the audit list what `actor` did in the web UI. A failure
    /// to record is logged; what was done stands.
    async fn audit_web(&self, actor: crate::store::users::LocalUserId, action: &str, target: &str) {
        self.audit_web_as(actor, action, Some(target), "ok").await;
    }

    async fn audit_web_as(
        &self,
        actor: crate::store::users::LocalUserId,
        action: &str,
        target: Option<&str>,
        outcome: &str,
    ) {
        audit_web_in(self.auth.store(), actor, action, target, outcome).await;
    }

    /// The caller's answer to the waiting request `id`: where to send
    /// their browser.
    pub(crate) async fn oauth_decide(
        &self,
        ext: &Extensions,
        id: &str,
        allow: bool,
        scopes: &[String],
    ) -> RpcResult<String> {
        let (session, user) = self.caller(ext).await?;
        let client = self
            .oauth
            .pending(id, user.role.is_admin())
            .map(|p| p.client_name);
        match self
            .oauth
            .decide(id, user.user, &session, user.role.is_admin(), allow, scopes)
            .await
        {
            Ok(to) => {
                if let (true, Some(client)) = (allow, client) {
                    self.audit_web(user.user, "app.connect", &client).await;
                }
                Ok(to.to_string())
            }
            Err(e @ (DecideError::NoSuchRequest | DecideError::Invalid(_))) => {
                Err(error(error_code::INVALID_INPUT, e.to_string()))
            }
            Err(e @ DecideError::SessionEnded) => {
                Err(error(error_code::UNAUTHENTICATED, e.to_string()))
            }
            Err(DecideError::Store(e)) => Err(internal(e)),
        }
    }

    /// Note that the session `token` is the web UI's: what set it as a
    /// browser's cookie (P3-18). Only a label for the session list, so a
    /// failure is logged and the sign-in goes on.
    pub(crate) async fn mark_web_session(&self, token: &str) {
        let hash = crate::auth::SessionToken::from(token.to_owned()).hash();
        if let Err(e) = self.auth.store().mark_web_session(&hash).await {
            tracing::warn!(error = %e, "cannot mark a session as the web UI's");
        }
    }

    /// The server's metrics, if it keeps any.
    pub(crate) fn metrics(&self) -> Option<&crate::metrics::Metrics> {
        self.metrics.as_deref()
    }

    /// The registry, shared: for work moved to the blocking pool.
    pub(crate) fn metrics_shared(&self) -> Option<Arc<crate::metrics::Metrics>> {
        self.metrics.clone()
    }

    /// Playback debug's parts (P3-15), if this server has them.
    fn playback_debug(&self) -> RpcResult<&crate::playback_debug::PlaybackDebug> {
        self.playback.as_deref().ok_or_else(|| {
            error(
                error_code::NOT_CONFIGURED,
                "this admin API has no playback to look at",
            )
        })
    }

    /// How the session cookie is sent now.
    pub(crate) fn cookies(&self) -> &CookiePolicy {
        &self.cookies
    }

    /// Why the server cannot offer passkeys, if it cannot.
    pub(crate) fn passkeys_unavailable(&self) -> Option<&str> {
        self.passkeys.unavailable()
    }

    /// Whether `setup` would take a code now: no users, and a code was
    /// made at start. What a browser's first page decides on.
    pub(crate) async fn setup_open(&self) -> RpcResult<bool> {
        if self.setup_code.is_none() {
            return Ok(false);
        }
        Ok(self
            .auth
            .store()
            .user_count()
            .await
            .map_err(IntoRpc::into_rpc)?
            == 0)
    }

    /// Whether `given` is the setup code, while setup can be done at all;
    /// guesses are limited as failed logins are, per caller (PX-09 finding
    /// 24): under one name for all, five wrong codes from anyone kept the
    /// owner from setting the server up. The code is 59 random bits, so
    /// guesses from many places at five each get nowhere.
    ///
    /// The code is kept for the process's life, but authorizes nothing
    /// once any user exists (CR-11 N10, checked at the 2026-10-12
    /// review): it is made only when the server starts with no users
    /// (`serve.rs`); `setup` and `setupPasskeyFinish` insert the first admin
    /// only `WHERE NOT EXISTS (SELECT 1 FROM users)` (`add_first_user`),
    /// and `setupPasskeyBegin` and `/auth/setup/check` ask
    /// [`AdminApi::setup_open`] after the code; and no user row is ever
    /// deleted (leaving disables one). So it is one-shot without being
    /// dropped. What it still answers after setup is whether a guess was
    /// right, counted as every guess is, about a code that opens nothing.
    fn setup_code(&self, ext: &Extensions, given: &str) -> RpcResult<()> {
        let Some(code) = &self.setup_code else {
            return Err(UserError::AlreadySetUp.into_rpc());
        };
        let source = source(ext)?;
        let what = format!("setup@{}", source.as_deref().unwrap_or_default());
        // Counted before it is checked (A-13), and taken back if right.
        let guess = self
            .auth
            .guess(what, source)
            .map_err(|retry_after| LoginError::RateLimited { retry_after })
            .map_err(IntoRpc::into_rpc)?;
        if !code.matches(given) {
            return Err(error(
                error_code::INVALID_SETUP_CODE,
                "that is not the setup code in the server's log",
            ));
        }
        self.auth.guessed_right(guess);
        Ok(())
    }

    /// Log that `request` was refused with `code` (finding 46), if that
    /// code is a refusal and the log is not full for the caller's address
    /// ([`crate::refusals`]). Who it was is looked up only then.
    pub(crate) async fn refused(
        &self,
        channel: Channel,
        request: &str,
        ext: &Extensions,
        code: i32,
    ) {
        let bearer = ext.get::<Bearer>();
        let kind = match code {
            error_code::UNAUTHENTICATED if bearer.is_none() => Kind::NoSession,
            error_code::UNAUTHENTICATED => Kind::Unauthenticated,
            error_code::FORBIDDEN => Kind::Forbidden,
            error_code::RECENT_SIGN_IN_REQUIRED => Kind::RecentSignInRequired,
            error_code::RATE_LIMITED => Kind::RateLimited,
            error_code::INVALID_CREDENTIALS
            | error_code::INVALID_SETUP_CODE
            | error_code::PASSKEY_REFUSED
            | error_code::NO_SUCH_SIGN_IN_CODE => Kind::SignInFailed,
            _ => return,
        };
        // The address itself, loopback included: unlike the failure
        // limit's source, the log is not shared out by it.
        let source = ext
            .get::<Peer>()
            .and_then(|Peer(ip)| *ip)
            .map_or_else(|| "-".to_owned(), |ip| ip.to_canonical().to_string());
        let refusals = self.auth.refusals();
        if !refusals.admit(&source, kind, channel) {
            return;
        }
        let owner = match bearer {
            Some(Bearer(token)) => self.auth.session_owner(token).await.ok().flatten(),
            None => None,
        };
        let given = ext.get::<Attempt>().and_then(Attempt::given);
        let reason = match kind {
            Kind::NoSession => "no session",
            Kind::Unauthenticated => match &owner {
                None => "no such session",
                Some(owner) if !owner.live => "session ended",
                Some(owner) if owner.endpoint_id.is_some() => {
                    "an app's session, not the admin API's"
                }
                Some(_) => "session is not valid",
            },
            Kind::Forbidden => "admins only",
            Kind::RecentSignInRequired => "sign-in too old for this change",
            Kind::RateLimited => "rate-limited",
            Kind::SignInFailed => match code {
                error_code::INVALID_CREDENTIALS => match &given {
                    Some(username) => self.auth.why_password_refused(username).await,
                    None => "wrong password",
                },
                error_code::INVALID_SETUP_CODE => "wrong setup code",
                error_code::PASSKEY_REFUSED => "passkey refused",
                _ => "wrong device sign-in code",
            },
            Kind::ProfileLocked => "profile locked",
            // Only the client protocol has a Hello.
            Kind::HelloRefused => return,
        };
        crate::refusals::log(&Refusal {
            kind,
            channel,
            request: request.to_owned(),
            source,
            user: given.or(owner.map(|owner| owner.username)),
            reason: reason.to_owned(),
        });
    }

    /// The backups, where this server has them (RFC-012).
    fn backups(&self) -> RpcResult<&Arc<crate::backup::Backups>> {
        self.backups.as_ref().ok_or_else(|| {
            error(
                error_code::NOT_CONFIGURED,
                "this server keeps no state to back up",
            )
        })
    }

    /// The identity key's public half, as the apps pin it; `None` before
    /// the server has one.
    async fn endpoint_id(&self) -> RpcResult<Option<spoolframe_protocol::EndpointKey>> {
        self.backups()?.endpoint_id().await.map_err(internal)
    }

    /// How the server's secrets are kept on disk (RFC-013); `None` for a
    /// server that keeps no state, or was not told.
    async fn secret_sealing(&self) -> RpcResult<Option<spoolframe_admin_api::SecretSealing>> {
        self.secret_sealing_given(None).await
    }

    /// [`Self::secret_sealing`], with whether the key is saved when the
    /// caller read it already: the store is asked only when it matters,
    /// a plain key that `auto` would seal on a machine with systemd.
    async fn secret_sealing_given(
        &self,
        saved: Option<bool>,
    ) -> RpcResult<Option<spoolframe_admin_api::SecretSealing>> {
        let Some(backups) = &self.backups else {
            return Ok(None);
        };
        let Some(at_start) = backups.sealing() else {
            return Ok(None);
        };
        let matters = at_start.source.is_none()
            && at_start.setting == crate::sealing::Sealing::Auto
            && at_start.systemd;
        let saved = match saved {
            Some(saved) => saved,
            None if !matters => false,
            None => match self.endpoint_id().await? {
                Some(id) => self
                    .auth
                    .store()
                    .key_saved(&id)
                    .await
                    .map_err(internal)?
                    .is_some(),
                None => false,
            },
        };
        Ok(Some(crate::sealing::status(
            at_start.source,
            at_start.setting,
            at_start.systemd,
            saved,
        )))
    }

    /// The backup `token` names, taken for its one download by the admin
    /// who made it, signed in recently (RFC-012): the file holds every
    /// secret the server has, as `backupCreate` does. `NO_SUCH_LINK` for
    /// one that is not there, another admin's, used or over. Nothing is
    /// recorded yet: [`BackupDownloaded::record`] does, once the whole
    /// file was sent.
    pub(crate) async fn backup_take(
        &self,
        ext: &Extensions,
        token: &str,
    ) -> RpcResult<(crate::backup::ready::Taken, BackupDownloaded)> {
        let user = self.recent_admin(ext).await?;
        let backups = self.backups()?;
        let Some(taken) = backups.take(token, &user.user.to_string()) else {
            return Err(error(
                error_code::NO_SUCH_LINK,
                "no such backup: each is downloaded once, within ten minutes, by the admin who made it",
            ));
        };
        let downloaded = BackupDownloaded {
            store: self.auth.store().clone(),
            backups: backups.clone(),
            endpoint_id: taken.endpoint_id,
            user: user.user,
            file_name: taken.file_name.clone(),
        };
        Ok((taken, downloaded))
    }

    /// The caller's live session, checked on every call so a revoked
    /// session or a disabled user stops at once.
    async fn caller(&self, ext: &Extensions) -> RpcResult<(String, ApiSessionUser)> {
        let (session, user) = self.any_caller(ext).await?;
        if user.password_change_only {
            return Err(error(
                error_code::PASSWORD_CHANGE_REQUIRED,
                "choose a new password first",
            ));
        }
        Ok((session, user))
    }

    /// The caller, even in a session a one-time password opened, which
    /// may only choose a new password, sign out, or ask who it is; with
    /// their session's token hash, what the store knows it by. These
    /// helpers hand out the hash, never the bearer token itself.
    async fn any_caller(&self, ext: &Extensions) -> RpcResult<(String, ApiSessionUser)> {
        let Some(Bearer(token)) = ext.get::<Bearer>() else {
            return Err(error(error_code::UNAUTHENTICATED, "log in first"));
        };
        let session = SessionToken::from(token.clone()).hash();
        match self
            .auth
            .api_session_by_hash(&session)
            .await
            .map_err(internal)?
        {
            Some(user) => Ok((session, user)),
            None => Err(error(error_code::UNAUTHENTICATED, "session is not valid")),
        }
    }

    /// The caller, if an admin. The role is the user's now, not when the
    /// session began: a demoted admin's next `admin.*` call is refused.
    async fn admin(&self, ext: &Extensions) -> RpcResult<ApiSessionUser> {
        Ok(self.admin_session(ext).await?.1)
    }

    /// [`Self::admin`], with the session's token hash: for a call that keeps
    /// the admin's own session, in one lookup.
    async fn admin_session(&self, ext: &Extensions) -> RpcResult<(String, ApiSessionUser)> {
        let (session, user) = self.caller(ext).await?;
        if user.role.is_admin() {
            Ok((session, user))
        } else {
            Err(error(error_code::FORBIDDEN, "admins only"))
        }
    }

    /// The caller, if they proved who they are in this session within
    /// [`RECENT_SIGN_IN`] (P3-03): what a sensitive change needs, so a
    /// session left open, or its stolen cookie, cannot make one.
    async fn recently_signed_in(&self, ext: &Extensions) -> RpcResult<(String, ApiSessionUser)> {
        let (session, user) = self.caller(ext).await?;
        recent(&user, self.auth.store().now())?;
        Ok((session, user))
    }

    /// The caller, if an admin who signed in within [`RECENT_SIGN_IN`]
    /// (PX-09 finding 3): what an admin change needs that could take over
    /// an account or the server, so an admin session left open, or its
    /// stolen cookie, cannot make one. The role is checked first, so a
    /// consumer is told `FORBIDDEN`, not asked to confirm.
    async fn recent_admin(&self, ext: &Extensions) -> RpcResult<ApiSessionUser> {
        Ok(self.recent_admin_session(ext).await?.1)
    }

    /// [`Self::recent_admin`], with the session's token hash, in one lookup.
    async fn recent_admin_session(&self, ext: &Extensions) -> RpcResult<(String, ApiSessionUser)> {
        let (session, user) = self.admin_session(ext).await?;
        recent(&user, self.auth.store().now())?;
        Ok((session, user))
    }

    /// `typed` as a device sign-in code (P3-07) and the guess it is, if
    /// `user` (the caller, checked live by the handler) may try one now.
    /// Any live web session may: it was made by a full sign-in, and the
    /// PIN lock (P2-08) is a device's, which a browser is not. Codes are
    /// short, so guessing them is
    /// limited as passwords are, against `user` and where they are: the
    /// guess is counted as wrong before it is checked (A-13), and only
    /// [`Auth::guessed_right`] takes it back. A malformed code is a wrong
    /// one.
    fn sign_in_code(
        &self,
        ext: &Extensions,
        user: ApiSessionUser,
        typed: &str,
    ) -> RpcResult<(String, Guess)> {
        let (what, from) = sign_in_code_keys(ext, user)?;
        let guess = self
            .auth
            .guess(what, from)
            .map_err(|retry_after| LoginError::RateLimited { retry_after })
            .map_err(IntoRpc::into_rpc)?;
        match spoolframe_protocol::device_sign_in::normalize(typed) {
            Some(code) => Ok((code, guess)),
            None => Err(wrong_sign_in_code()),
        }
    }

    /// The account `user` is.
    async fn account(&self, user: ApiSessionUser) -> RpcResult<UserRecord> {
        self.auth
            .store()
            .user_by_id(user.user)
            .await
            .map_err(IntoRpc::into_rpc)?
            .ok_or_else(|| error(error_code::UNAUTHENTICATED, "session is not valid"))
    }

    /// Who a change by `caller` is by, as an invite or a pair keeps it,
    /// and where it was made: the admin's username from the web UI's
    /// pages, which send their origin; the CLI, which does not, as
    /// [`spoolframe_admin_api::invite::MADE_BY_CLI`].
    pub(crate) async fn maker(
        &self,
        ext: &Extensions,
        caller: ApiSessionUser,
    ) -> RpcResult<(String, crate::store::invites::InviteOrigin)> {
        use crate::store::invites::InviteOrigin;
        Ok(if ext.get::<PageOrigin>().is_some() {
            (self.account(caller).await?.username, InviteOrigin::Web)
        } else {
            (
                spoolframe_admin_api::invite::MADE_BY_CLI.to_owned(),
                InviteOrigin::Cli,
            )
        })
    }

    /// A stored passkey as the API shows it.
    fn passkey_entry(&self, p: PasskeyRecord) -> PasskeyEntry {
        // An app's made for the relying party every server once shared is
        // an app's that signs in nowhere now (PX-14).
        PasskeyEntry {
            usable: p.rp_id == self.passkeys.app_rp_id()
                || self.passkeys.rp_id() == Some(p.rp_id.as_str()),
            app: spoolframe_protocol::is_app_rp_id(&p.rp_id),
            id: p.credential_id.into_string(),
            name: p.name,
            created_at: p.created_at,
            last_used_at: p.last_used_at,
            rp_id: p.rp_id,
        }
    }

    async fn passkey_entries(
        &self,
        user: crate::store::users::LocalUserId,
    ) -> RpcResult<Vec<PasskeyEntry>> {
        let passkeys = self
            .auth
            .store()
            .list_passkeys(user)
            .await
            .map_err(internal)?;
        Ok(passkeys
            .into_iter()
            .map(|p| self.passkey_entry(p))
            .collect())
    }

    /// `u` as the API shows it, with whether their logins are limited now.
    fn info(&self, u: UserRecord) -> UserInfo {
        let limited = self.auth.login_limited(&u.username);
        info(u, limited)
    }

    async fn user_info(&self, username: &str) -> RpcResult<UserInfo> {
        let name = normalize_username(username).map_err(IntoRpc::into_rpc)?;
        self.auth
            .store()
            .user_by_name(&name)
            .await
            .map_err(IntoRpc::into_rpc)?
            .map(|u| self.info(u))
            .ok_or_else(|| UserError::NoSuchUser(name).into_rpc())
    }
}

impl From<ChangeError> for ErrorObjectOwned {
    fn from(e: ChangeError) -> Self {
        match &e {
            ChangeError::Setting(SettingError::Locked { .. }) => {
                error(error_code::SETTING_LOCKED, e.to_string())
            }
            ChangeError::Setting(_) | ChangeError::Secret { .. } => {
                error(error_code::INVALID_INPUT, e.to_string())
            }
            ChangeError::Conflict { .. } | ChangeError::UnknownStep(_) => {
                error(error_code::INVALID_INPUT, e.to_string())
            }
            ChangeError::Write(_) => internal(e),
        }
    }
}

impl From<LibraryError> for ErrorObjectOwned {
    fn from(e: LibraryError) -> Self {
        match e {
            LibraryError::NoSuchLibrary(_)
            | LibraryError::NoSuchServer(_)
            | LibraryError::Invalid(_) => error(error_code::INVALID_INPUT, e.to_string()),
            LibraryError::Unavailable(_) => error(error_code::UNAVAILABLE, e.to_string()),
            LibraryError::NotSetUp => error(error_code::NOT_CONFIGURED, e.to_string()),
            LibraryError::Change(e) => e.into(),
            LibraryError::Config(e) => internal(e),
        }
    }
}

impl IntoRpc for LinkError {
    fn into_rpc(self) -> ErrorObjectOwned {
        match &self {
            LinkError::NotYourPin => error(error_code::INVALID_INPUT, self.to_string()),
            LinkError::TooMany { retry_after } => LoginError::RateLimited {
                retry_after: *retry_after,
            }
            .into_rpc(),
            LinkError::ByConfig => error(error_code::NOT_CONFIGURED, self.to_string()),
            LinkError::PlexTv(_) => error(error_code::UNAVAILABLE, self.to_string()),
            LinkError::Io(_) | LinkError::Users(_) | LinkError::Store(_) => internal(self),
        }
    }
}

impl IntoRpc for IdentityError {
    fn into_rpc(self) -> ErrorObjectOwned {
        match &self {
            IdentityError::NoSuchLink => error(error_code::NO_SUCH_LINK, self.to_string()),
            IdentityError::LinkedToAnother | IdentityError::ProviderLinked => {
                error(error_code::LINK_REFUSED, self.to_string())
            }
            IdentityError::LastSignInMethod => {
                error(error_code::LAST_SIGN_IN_METHOD, self.to_string())
            }
            IdentityError::Store(_) => internal(self),
        }
    }
}

impl IntoRpc for OidcError {
    fn into_rpc(self) -> ErrorObjectOwned {
        match &self {
            OidcError::NoSuchProvider(_) | OidcError::NotConfigured(_) => {
                error(error_code::NOT_CONFIGURED, self.to_string())
            }
            OidcError::Unavailable { provider, .. } => error(
                error_code::UNAVAILABLE,
                format!(
                    "{provider} can't be reached right now. Sign in another way, or try again later."
                ),
            ),
            OidcError::Busy => error(error_code::UNAVAILABLE, self.to_string()),
            OidcError::NoFlow | OidcError::Refused { .. } => {
                error(error_code::INVALID_INPUT, self.to_string())
            }
            OidcError::NoRandomness(_) => internal(self),
        }
    }
}

/// What a sign-in provider's callback comes to (P3-04), for the browser.
#[derive(Debug)]
pub(crate) enum SsoOutcome {
    /// Signed in: the session cookie, then the page the sign-in began on,
    /// or the start page.
    SignedIn { done: LoggedIn, to: String },
    /// Back to a page, which says what happened: `/login?sso=unlinked`.
    Back(String),
}

/// Where a sign-in that did not sign in goes: the page it began on, else
/// the login page.
fn sign_in_page(return_to: Option<&ReturnTo>) -> &str {
    return_to.map_or("/login", ReturnTo::as_str)
}

/// What happened, as the pages read it from `?sso=`, after whatever query
/// `page` has.
fn back(page: &str, what: &str, provider: Option<&str>) -> SsoOutcome {
    let mut url = url::Url::parse("http://page.invalid")
        .and_then(|base| base.join(page))
        .expect("a page on this server");
    url.set_fragment(None);
    url.query_pairs_mut().append_pair("sso", what);
    if let Some(name) = provider {
        url.query_pairs_mut().append_pair("provider", name);
    }
    SsoOutcome::Back(format!(
        "{}?{}",
        url.path(),
        url.query().unwrap_or_default()
    ))
}

/// A failed flow, as the page it began on says it.
fn failed(page: &str, e: &OidcError) -> SsoOutcome {
    match e {
        OidcError::Unavailable { provider, .. } => back(page, "unavailable", Some(provider)),
        OidcError::NoFlow => back(page, "expired", None),
        OidcError::Refused { provider, .. } => back(page, "failed", Some(provider)),
        OidcError::NoSuchProvider(_)
        | OidcError::NotConfigured(_)
        | OidcError::Busy
        | OidcError::NoRandomness(_) => back(page, "failed", None),
    }
}

impl IntoRpc for TrustError {
    fn into_rpc(self) -> ErrorObjectOwned {
        match self {
            TrustError::NoSuchDevice => error(error_code::NO_SUCH_DEVICE, self.to_string()),
            TrustError::AutoLoginUntrusted => error(error_code::INVALID_INPUT, self.to_string()),
            TrustError::Store(_) => internal(self),
        }
    }
}

impl IntoRpc for PinError {
    fn into_rpc(self) -> ErrorObjectOwned {
        match &self {
            PinError::NoPin => error(error_code::INVALID_INPUT, self.to_string()),
            PinError::NoSuchDevice => error(error_code::NO_SUCH_DEVICE, self.to_string()),
            PinError::Store(_) => internal(self),
        }
    }
}

/// The answer for a code that is not pending.
fn wrong_sign_in_code() -> ErrorObjectOwned {
    error(
        error_code::NO_SUCH_SIGN_IN_CODE,
        "that is not a sign-in code a device is showing now",
    )
}

/// The failure limit's keys for device sign-in codes tried by `user` from
/// a browser: the user's is the one their phone counts under too
/// (`crate::client`), so both share one allowance.
fn sign_in_code_keys(
    ext: &Extensions,
    user: ApiSessionUser,
) -> RpcResult<(String, Option<String>)> {
    Ok((
        format!("devcode:{}", user.user),
        source(ext)?.map(|address| format!("devcode@{address}")),
    ))
}

/// The device the admin API names by `text`, where the store looks it up.
/// The store holds each device's key as lowercase hex and matched the
/// text against that, so only that spelling names a device: other text,
/// a key or not, is answered as `unknown`, the store's own answer for a
/// device it does not have.
fn device_key(text: &str, unknown: impl IntoRpc) -> RpcResult<EndpointKey> {
    text.parse::<EndpointKey>()
        .ok()
        .filter(|key| key.to_string() == text)
        .ok_or_else(|| unknown.into_rpc())
}

/// What the store answers a trust change for a device the user does not
/// have: it refuses auto-login without trust before it looks.
fn no_device_to_trust(trusted: bool, auto_login: bool) -> TrustError {
    if auto_login && !trusted {
        TrustError::AutoLoginUntrusted
    } else {
        TrustError::NoSuchDevice
    }
}

fn device(d: DeviceRecord) -> DeviceEntry {
    DeviceEntry {
        platform: d.platform(),
        endpoint_id: d.endpoint_id.to_string(),
        name: d.name,
        last_seen_at: d.last_seen_at,
        pin_required: d.pin_required,
        trusted: d.trusted,
        auto_login: d.auto_login,
    }
}

/// `RECENT_SIGN_IN_REQUIRED` unless `user` proved who they are in this
/// session within [`RECENT_SIGN_IN`].
fn recent(user: &ApiSessionUser, now: i64) -> RpcResult<()> {
    let age = now - user.authenticated_at;
    if age > RECENT_SIGN_IN.as_secs() as i64 {
        return Err(error(
            error_code::RECENT_SIGN_IN_REQUIRED,
            "confirm it is you: enter your password, or sign in again",
        ));
    }
    Ok(())
}

/// Whether a setting is one whose change could take the server over: the
/// admin listener, its cookies, proxies and public URL (`admin.*`),
/// sign-in providers (`auth.*`), the programs the server runs and
/// whether they are confined (`media.*`, PX-11 finding 34), the first
/// Plex server's token (`plex.token`, finding 44), as
/// `plexServerSetToken` is for every server's, and where the kept tokens
/// are sent (finding 47): the first server's address (`plex.url`) and the
/// others' (`plex.servers`, one key with their names and path mappings,
/// so all of it). The file read and sent as the first server's token
/// (`plex.token_file`, finding 57) is that token as much as `plex.token`
/// is. A name alone (`plex.name`) sends nothing anywhere. And
/// the OTLP export (`telemetry.*`, finding 56): its endpoint receives
/// every span, metric and log record, refusal lines with usernames
/// among them, and its headers are a secret sent with each export.
/// And the network (`network.*`, finding 61): the endpoint's port and
/// relays, the addresses it announces and its public ones (`network.wan`,
/// P6-02) are where signed-in devices are told to connect. Pinning keeps
/// another host from passing for this server, but a device still
/// connects out to an address it is given and so shows where it is.
/// And HTTP playback (`http_playback.*`, PX-49): `listen` opens a port of
/// plain HTTP, and `address` is the host in every URL apps are given,
/// each carrying a playback's token, so whoever names it is sent them.
/// And MCP (`mcp.*`, PX-42): it opens an authorization server through
/// which apps get tokens that act for users. And the subtitle sites
/// (`opensubtitles.*`, `subdl.*`, `subtitles.sources`, PX-02): the keys
/// and the account the server signs in with, each a reference to one of
/// its environment variables, and which sites are sent the items'
/// ids and file hashes. And the copy and download areas (`optimized.*`,
/// `downloads.*`): the server removes the files it no longer wants
/// there, so a folder named by mistake, or on purpose, loses some.
/// And the libraries (`libraries`): which sources are served is what
/// each one's sharing applies to, and the methods that change them one
/// by one (`libraryRemove`, `sourceSharingSet`) ask for a recent
/// sign-in, so setting or unsetting the whole list asks for one too
/// (review of 0.22).
fn sensitive_setting(key: &str) -> bool {
    key.starts_with("admin.")
        || key.starts_with("opensubtitles.")
        || key.starts_with("subdl.")
        || key == "subtitles.sources"
        || key == "libraries"
        || key.starts_with("mcp.")
        || key.starts_with("http_playback.")
        || key.starts_with("auth.")
        || key.starts_with("media.")
        || key.starts_with("network.")
        || key.starts_with("telemetry.")
        || key.starts_with("optimized.")
        || key.starts_with("downloads.")
        // Turning federation on lets other servers pair with this one:
        // Settings' Sensitive block, with the public address and proxies.
        || key == "experimental.federation"
        || [PLEX_TOKEN, "plex.token_file", "plex.url", "plex.servers"].contains(&key)
}

impl AdminApi {
    /// The runtime settings, and the admin changing them, by name for the
    /// log.
    async fn settings_as_admin(
        &self,
        ext: &Extensions,
    ) -> RpcResult<(&Arc<RuntimeSettings>, String)> {
        let user = self.admin(ext).await?;
        let Some(settings) = &self.settings else {
            return Err(error(
                error_code::NOT_CONFIGURED,
                "this server does not change settings at run time",
            ));
        };
        Ok((settings, self.account(user).await?.username))
    }

    /// As [`AdminApi::settings_as_admin`], for a change that needs a recent
    /// sign-in when `sensitive`.
    async fn settings_as_recent_admin(
        &self,
        ext: &Extensions,
        sensitive: bool,
    ) -> RpcResult<(&Arc<RuntimeSettings>, String)> {
        let (settings, by) = self.settings_as_admin(ext).await?;
        if sensitive {
            self.recent_admin(ext).await?;
        }
        Ok((settings, by))
    }

    fn plex(&self) -> RpcResult<Arc<PlexCatalog>> {
        self.plex.plex().ok_or_else(|| {
            error(
                error_code::NOT_CONFIGURED,
                "this server is not set up: no Plex server is configured",
            )
        })
    }

    /// Every user's Plex link (P3-12).
    fn accounts(&self) -> RpcResult<&PlexAccounts> {
        self.accounts.as_deref().ok_or_else(|| {
            error(
                error_code::NOT_CONFIGURED,
                "this server does not link Plex accounts",
            )
        })
    }

    /// `user`, their Plex link and their last run, as the API shows them.
    fn plex_user(&self, user: UserRecord, link: Option<Link>) -> PlexUser {
        let (last_run, running) = match (&self.plex_sync, &link) {
            (Some(sync), Some(_)) => sync.status(user.id),
            _ => (None, false),
        };
        PlexUser {
            username: user.username,
            display_name: user.display_name,
            link: link.map(|l| l.shown()),
            last_run,
            running,
            directions: Vec::new(),
        }
    }

    /// The token the caller's Plex account is reached with: their own
    /// link's, or, for the config's owner, the first server's.
    async fn account_token(
        &self,
        user: crate::store::users::LocalUserId,
    ) -> RpcResult<Option<String>> {
        let accounts = self.accounts()?;
        Ok(match accounts.link(user).await.map_err(internal)? {
            Some(Link::Account(a)) => Some(a.token),
            Some(Link::Owner) => match &self.settings {
                Some(settings) => settings.plex_token().await,
                None => None,
            },
            None => None,
        })
    }

    /// The caller's own account.
    async fn me(&self, ext: &Extensions) -> RpcResult<UserRecord> {
        let (_, user) = self.caller(ext).await?;
        self.auth
            .store()
            .user_by_id(user.user)
            .await
            .map_err(IntoRpc::into_rpc)?
            .ok_or_else(|| error(error_code::UNAUTHENTICATED, "session is not valid"))
    }

    /// A linked identity as the API shows it.
    fn sso_link(&self, r: IdentityRecord) -> SsoLink {
        SsoLink {
            provider: self.oidc.provider_of(&r.issuer),
            issuer: r.issuer,
            display: r.display,
            linked_at: r.linked_at,
            last_used_at: r.last_used_at,
        }
    }

    async fn sso_entries(&self, user: crate::store::users::LocalUserId) -> RpcResult<Vec<SsoLink>> {
        let links = self
            .auth
            .store()
            .user_identities(user)
            .await
            .map_err(internal)?;
        Ok(links.into_iter().map(|r| self.sso_link(r)).collect())
    }

    /// Begin a flow with sign-in provider `provider` (P3-04): `signIn`
    /// with no session; `link` (needs a recent sign-in, as adding a
    /// passkey does) and `confirm` in the caller's session.
    pub(crate) async fn sso_begin(
        &self,
        ext: &Extensions,
        provider: &str,
        purpose: &str,
        return_to: Option<&str>,
    ) -> RpcResult<Begun> {
        // Only a sign-in goes back to where it began; a link or a
        // confirmation goes back to My profile.
        if return_to.is_some() && purpose != "signIn" {
            return Err(error(
                error_code::INVALID_INPUT,
                "only a sign-in returns to the page it began on",
            ));
        }
        let return_to = match return_to.map(|r| (r, ReturnTo::parse(r))) {
            None => None,
            Some((_, Some(page))) => Some(page),
            Some((text, None)) => {
                return Err(error(
                    error_code::INVALID_INPUT,
                    format!("{text:?} is not a page on this server: a path starting with one /"),
                ));
            }
        };
        let purpose = match purpose {
            "signIn" => Purpose::SignIn { return_to },
            "link" => {
                let (session, user) = self.recently_signed_in(ext).await?;
                Purpose::Link {
                    user: user.user,
                    session,
                }
            }
            "confirm" => {
                let (session, user) = self.caller(ext).await?;
                Purpose::Confirm {
                    user: user.user,
                    session,
                }
            }
            other => {
                return Err(error(
                    error_code::INVALID_INPUT,
                    format!("{other:?} is not signIn, link or confirm"),
                ));
            }
        };
        let source = source(ext)?;
        self.oidc
            .begin(provider, purpose, source.as_deref())
            .await
            .map_err(IntoRpc::into_rpc)
    }

    /// The provider's callback: `code` (or, without, its `error`) for
    /// the flow under `state`, with the response's `iss` if it has one,
    /// from the browser whose flow cookie is `browser`. Never an error:
    /// each outcome is a page to go to.
    pub(crate) async fn sso_callback(
        &self,
        state: &str,
        code: Option<&str>,
        iss: Option<&str>,
        browser: Option<&str>,
        route: Option<&str>,
    ) -> SsoOutcome {
        let Some(code) = code else {
            return match self.oidc.decline(state, iss, browser, route) {
                Ok(Purpose::SignIn { return_to }) => {
                    back(sign_in_page(return_to.as_ref()), "cancelled", None)
                }
                Ok(_) => back("/profile", "cancelled", None),
                Err((Some(Purpose::SignIn { return_to }), e)) => {
                    failed(sign_in_page(return_to.as_ref()), &e)
                }
                Err((None, e)) => failed("/login", &e),
                Err((Some(_), e)) => failed("/profile", &e),
            };
        };
        match self.oidc.finish(state, code, iss, browser, route).await {
            Ok((purpose, identity)) => match self.sso_done(purpose, identity).await {
                Ok(outcome) => outcome,
                Err(e) => {
                    tracing::error!(error = %e.message(), "single sign-on");
                    back("/login", "failed", None)
                }
            },
            Err((Some(Purpose::SignIn { return_to }), e)) => {
                failed(sign_in_page(return_to.as_ref()), &e)
            }
            Err((None, e)) => failed("/login", &e),
            Err((Some(_), e)) => failed("/profile", &e),
        }
    }

    /// A callback that is no authorization response (a parameter
    /// repeated, or a code with an error): the flow under `state`, if
    /// one is named once, ends, and nothing is sent to the provider.
    pub(crate) fn sso_malformed(&self, state: Option<&str>, browser: Option<&str>) -> SsoOutcome {
        let Some(state) = state else {
            return back("/login", "failed", None);
        };
        match self.oidc.refuse(state, browser) {
            (Some(Purpose::SignIn { return_to }), e) => {
                failed(sign_in_page(return_to.as_ref()), &e)
            }
            (None, OidcError::NoFlow) => back("/login", "failed", None),
            (None, e) => failed("/login", &e),
            (Some(_), e) => failed("/profile", &e),
        }
    }

    async fn sso_done(&self, purpose: Purpose, identity: Identity) -> RpcResult<SsoOutcome> {
        let store = self.auth.store();
        let provider = identity.provider.as_str();
        match purpose {
            Purpose::SignIn { return_to } => {
                let page = sign_in_page(return_to.as_ref());
                let Some(user) = store
                    .identity_signs_in(&identity.issuer, &identity.subject)
                    .await
                    .map_err(internal)?
                else {
                    // Never an account made, never one found by email.
                    tracing::info!(
                        provider,
                        "an account not linked to any user tried to sign in"
                    );
                    return Ok(back(page, "unlinked", Some(provider)));
                };
                let Some(record) = store.user_by_id(user).await.map_err(IntoRpc::into_rpc)? else {
                    return Ok(back(page, "failed", Some(provider)));
                };
                if record.disabled_at.is_some() {
                    tracing::info!(username = %record.username, provider, "a disabled user tried to sign in");
                    return Ok(back(page, "failed", Some(provider)));
                }
                let token = match self.auth.open_api_session(user, SignedInWith::Sso).await {
                    Ok(token) => token,
                    // Disabled after the check above: refused as it is.
                    Err(crate::store::sessions::NewSessionError::Withdrawn) => {
                        tracing::info!(username = %record.username, provider, "a disabled user tried to sign in");
                        return Ok(back(page, "failed", Some(provider)));
                    }
                    Err(e) => return Err(internal(e)),
                };
                tracing::info!(username = %record.username, provider, "signed in with a sign-in provider (API session)");
                Ok(SsoOutcome::SignedIn {
                    done: LoggedIn {
                        token: token.expose().to_owned(),
                        username: record.username,
                        role: record.role,
                        password_change_required: false,
                    },
                    to: return_to.map_or_else(|| "/".to_owned(), |r| r.as_str().to_owned()),
                })
            }
            Purpose::Link { user, session } => {
                if !self.session_is(&session, user).await? {
                    return Ok(back("/login", "expired", None));
                }
                match store
                    .link_identity(
                        user,
                        &identity.issuer,
                        &identity.subject,
                        identity.display.as_deref(),
                    )
                    .await
                {
                    Ok(_) => {
                        tracing::info!(user = %user, provider, "sign-in provider account linked");
                        Ok(back("/profile", "linked", Some(provider)))
                    }
                    Err(IdentityError::LinkedToAnother) => {
                        tracing::warn!(
                            user = %user,
                            provider,
                            "refused to link an account another user has linked"
                        );
                        Ok(back("/profile", "taken", Some(provider)))
                    }
                    Err(IdentityError::ProviderLinked) => {
                        Ok(back("/profile", "already", Some(provider)))
                    }
                    Err(e) => Err(e.into_rpc()),
                }
            }
            Purpose::Confirm { user, session } => {
                if !self.session_is(&session, user).await? {
                    return Ok(back("/login", "expired", None));
                }
                let owner = store
                    .identity_owner(&identity.issuer, &identity.subject)
                    .await
                    .map_err(internal)?;
                if owner != Some(user) {
                    tracing::warn!(
                        user = %user,
                        provider,
                        "a sign-in provider account not linked to this user was offered as a confirmation"
                    );
                    return Ok(back("/profile", "notyours", Some(provider)));
                }
                store.confirm_session(&session).await.map_err(internal)?;
                Ok(back("/profile", "confirmed", Some(provider)))
            }
        }
    }

    /// Whether the session with token hash `session` is live, and
    /// `user`'s: a link or a confirmation lands only in the session that
    /// asked for it.
    async fn session_is(
        &self,
        session: &str,
        user: crate::store::users::LocalUserId,
    ) -> RpcResult<bool> {
        Ok(self
            .auth
            .store()
            .api_session(session)
            .await
            .map_err(internal)?
            .is_some_and(|s| s.user == user))
    }

    /// The sources hidden from `principal` (P9-12), for a `me.*` call
    /// to read the catalog [`crate::catalog::scope::within`].
    async fn hidden_from_user(
        &self,
        principal: Principal,
    ) -> std::collections::BTreeSet<spoolframe_types::LibraryId> {
        match &self.sharing {
            Some(sharing) => {
                let actor = crate::principal::local_actor(self.auth.store(), principal).await;
                sharing.hidden_from(&actor)
            }
            None => Default::default(),
        }
    }

    /// The title of the series or movie `scope` names, if the catalog
    /// answers by `until`.
    async fn title_of(
        &self,
        id: &spoolframe_types::MediaId,
        until: tokio::time::Instant,
    ) -> Option<String> {
        use spoolframe_catalog::Catalog as _;
        let found = tokio::time::timeout_at(until, self.plex.item(id))
            .await
            .ok()?
            .ok()?;
        match found.item {
            spoolframe_types::Item::Movie(m) => Some(m.title),
            spoolframe_types::Item::Show(s) => Some(s.title),
            spoolframe_types::Item::Episode(e) => Some(e.title),
            spoolframe_types::Item::Season(s) => Some(s.title),
            _ => None,
        }
    }

    /// The account called `username`.
    async fn record(&self, username: &str) -> RpcResult<UserRecord> {
        let name = normalize_username(username).map_err(IntoRpc::into_rpc)?;
        self.auth
            .store()
            .user_by_name(&name)
            .await
            .map_err(IntoRpc::into_rpc)?
            .ok_or_else(|| UserError::NoSuchUser(name).into_rpc())
    }
}

/// How long titles are waited for in a list of track overrides.
const TITLE_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

fn info(u: UserRecord, limited: Option<std::time::Duration>) -> UserInfo {
    UserInfo {
        // Rounded up: a wait of 0.4 s is still a wait.
        rate_limited_secs: limited.map(|d| d.as_secs() + u64::from(d.subsec_nanos() > 0)),
        username: u.username,
        display_name: u.display_name,
        role: u.role,
        created_at: u.created_at,
        disabled: u.disabled_at.is_some(),
        left_at: u.left_at,
        has_password: u.has_password,
        password_changed_at: u.password_changed_at,
        password_must_change: u.password_must_change,
        password_expires_at: u.password_expires_at,
        last_seen_at: u.last_seen_at,
        has_passkey: u.has_passkey,
        has_sso: u.has_sso,
        has_pin: u.has_pin,
        device_count: u.device_count,
        session_count: u.session_count,
        portable: u
            .ties
            .into_iter()
            .map(|tie| spoolframe_admin_api::PortableTie {
                id: tie.portable.to_string(),
                fingerprint: tie.portable.fingerprint(),
                tied_at: tie.tied_at,
                last_used_at: tie.last_used_at,
            })
            .collect(),
    }
}

/// Sever `user`'s tie to the identity `id` (P7-04, P7-09), `by` whom for
/// the log; `NO_SUCH_LINK` for an identity the account is not tied to,
/// one that is no identity's id too.
async fn untie(
    store: &crate::store::Store,
    user: crate::store::users::LocalUserId,
    username: &str,
    id: &str,
    by: &str,
) -> RpcResult<()> {
    let no_such = || {
        error(
            error_code::NO_SUCH_LINK,
            "the account is not tied to that portable identity",
        )
    };
    let portable: spoolframe_protocol::PortableUserId = id.parse().map_err(|_| no_such())?;
    if !store.untie(user, portable).await.map_err(internal)? {
        return Err(no_such());
    }
    tracing::info!(
        user = %username,
        portable = %portable.fingerprint(),
        "portable identity untied by {by}"
    );
    Ok(())
}

/// A session as the API shows it; `current` is the caller's own.
fn session_entry(s: SessionRecord, current: &str) -> SessionEntry {
    SessionEntry {
        platform: s.platform(),
        id: session_id(&s.token_hash),
        current: s.token_hash == current,
        device_name: s.device_name,
        created_at: s.created_at,
        last_used_at: s.last_used_at,
        endpoint_id: s.endpoint_id.map(|key| key.to_string()),
    }
}

/// A session's id for `me.revokeSession`: derived from its row's key, so it
/// is stable, and of no use without the session itself.
fn session_id(token_hash: &str) -> String {
    blake3::hash(format!("spoolframe session id {token_hash}").as_bytes()).to_hex()[..16].to_owned()
}

#[async_trait]
impl MeApiServer for AdminApi {
    async fn login(&self, ext: &Extensions, credentials: Credentials) -> RpcResult<LoggedIn> {
        Attempt::note(ext, &credentials.username);
        let source = source(ext)?;
        let login = self
            .auth
            .login_password(
                &credentials.username,
                &credentials.password,
                SessionBinding::Api,
                source.as_deref(),
                // A browser is no Iroh endpoint: the web's own sign-in
                // never makes trust (P4-01).
                false,
            )
            .await
            .map_err(IntoRpc::into_rpc)?;
        let username = normalize_username(&credentials.username).map_err(IntoRpc::into_rpc)?;
        tracing::info!(
            username = %username,
            peer = ?ext.get::<Peer>().and_then(|p| p.0),
            password_change_required = login.password_change_required,
            "signed in with a password (API session)"
        );
        Ok(LoggedIn {
            token: login.token.expose().to_owned(),
            username,
            role: login.role,
            password_change_required: login.password_change_required,
        })
    }

    async fn passkey_login_begin(&self, ext: &Extensions) -> RpcResult<PasskeyChallenge> {
        let source = source(ext)?;
        let (ceremony, options) = self
            .passkeys
            .begin_sign_in(source.as_deref())
            .map_err(IntoRpc::into_rpc)?;
        Ok(PasskeyChallenge {
            ceremony,
            options: serde_json::to_value(options).map_err(internal)?,
        })
    }

    async fn passkey_login_finish(
        &self,
        ext: &Extensions,
        ceremony: String,
        credential: serde_json::Value,
    ) -> RpcResult<LoggedIn> {
        let source = source(ext)?;
        let signed = serde_json::from_value(credential).map_err(|e| {
            error(
                error_code::INVALID_INPUT,
                format!("not what a browser's passkey signs: {e}"),
            )
        })?;
        // The API session is opened with the passkey's use, in one
        // transaction.
        let PasskeySignedIn { user, token } = self
            .passkeys
            .finish_sign_in(&self.auth, &ceremony, &signed, source.as_deref())
            .await
            .map_err(IntoRpc::into_rpc)?;
        tracing::info!(
            username = %user.username,
            peer = ?ext.get::<Peer>().and_then(|p| p.0),
            "signed in with a passkey (API session)"
        );
        Ok(LoggedIn {
            token: token.expose().to_owned(),
            username: user.username,
            role: user.role,
            password_change_required: false,
        })
    }

    async fn logout(&self, ext: &Extensions) -> RpcResult<()> {
        let (session, _) = self.any_caller(ext).await?;
        self.auth
            .store()
            .revoke_session(&session)
            .await
            .map_err(internal)
    }

    async fn who_am_i(&self, ext: &Extensions) -> RpcResult<UserInfo> {
        let (_, user) = self.any_caller(ext).await?;
        let record = self
            .auth
            .store()
            .user_by_id(user.user)
            .await
            .map_err(IntoRpc::into_rpc)?;
        record
            .map(|u| self.info(u))
            .ok_or_else(|| error(error_code::UNAUTHENTICATED, "session is not valid"))
    }

    async fn set_password(&self, ext: &Extensions, change: PasswordChange) -> RpcResult<()> {
        // The way out of a session a one-time password opened.
        let (session, user) = self.any_caller(ext).await?;
        let me = self.account(user).await?;
        if me.has_password {
            let source = source(ext)?;
            self.auth
                .check_password(&me.username, &change.current_password, source.as_deref())
                .await
                .map_err(IntoRpc::into_rpc)?;
            if change.new_password == change.current_password {
                return Err(error(
                    error_code::INVALID_INPUT,
                    "choose a password other than the current one",
                ));
            }
        } else {
            // Set up with a passkey, with no password to prove it is them:
            // a recent sign-in does, as for adding a passkey.
            recent(&user, self.auth.store().now())?;
        }
        let phc = hash_password(&change.new_password)
            .await
            .map_err(IntoRpc::into_rpc)?;
        // Every other session of theirs ends, on the web and on devices.
        let keep = session;
        let revoked = self
            .auth
            .store()
            .set_password(&me.username, &phc, Some(&keep))
            .await
            .map_err(IntoRpc::into_rpc)?;
        tracing::info!(
            username = %me.username,
            revoked,
            after_reset = user.password_change_only,
            "password changed by its user"
        );
        Ok(())
    }

    async fn sessions(&self, ext: &Extensions) -> RpcResult<Vec<SessionEntry>> {
        let (session, user) = self.caller(ext).await?;
        let current = session;
        let sessions = self
            .auth
            .store()
            .list_sessions(user.user)
            .await
            .map_err(internal)?;
        Ok(sessions
            .into_iter()
            .map(|s| session_entry(s, &current))
            .collect())
    }

    async fn pin_set(&self, ext: &Extensions, pin: String) -> RpcResult<()> {
        let (_, user) = self.recently_signed_in(ext).await?;
        let me = self.account(user).await?;
        let Some(digits) = pin_digits(&pin) else {
            return Err(error(error_code::INVALID_INPUT, "a PIN is 4 to 8 digits"));
        };
        let phc = hash_pin(&pin).await.map_err(IntoRpc::into_rpc)?;
        let told = self.auth.profile_ticket(me.id);
        self.auth
            .store()
            .set_pin(me.id, &phc, digits)
            .await
            .map_err(internal)?;
        told.tell(ProfileNews::PinChanged {
            user: me.id,
            required: true,
            device: None,
            except: None,
        });
        tracing::info!(username = %me.username, "PIN set");
        Ok(())
    }

    async fn pin_clear(&self, ext: &Extensions) -> RpcResult<()> {
        let (_, user) = self.recently_signed_in(ext).await?;
        let told = self.auth.profile_ticket(user.user);
        self.auth
            .store()
            .clear_pin(user.user)
            .await
            .map_err(internal)?;
        told.tell(ProfileNews::PinChanged {
            user: user.user,
            required: false,
            device: None,
            except: None,
        });
        tracing::info!(user = %user.user, "PIN removed by its user");
        Ok(())
    }

    async fn devices(&self, ext: &Extensions) -> RpcResult<Vec<DeviceEntry>> {
        let me = self.me(ext).await?;
        let devices = self
            .auth
            .store()
            .user_devices(me.id)
            .await
            .map_err(internal)?;
        Ok(devices.into_iter().map(device).collect())
    }

    async fn set_pin_required(
        &self,
        ext: &Extensions,
        endpoint_id: String,
        required: bool,
    ) -> RpcResult<()> {
        // Asking for the PIN guards the device more; no longer asking is
        // a sensitive change, as removing the PIN is.
        let (_, user) = if required {
            self.caller(ext).await?
        } else {
            self.recently_signed_in(ext).await?
        };
        let told = self.auth.profile_ticket(user.user);
        let device = device_key(&endpoint_id, PinError::NoSuchDevice)?;
        self.auth
            .store()
            .set_pin_required(user.user, &device, required)
            .await
            .map_err(IntoRpc::into_rpc)?;
        // That device alone, as for `admin.userSetPinRequired`.
        told.tell(ProfileNews::PinChanged {
            user: user.user,
            required,
            device: Some(device.to_string()),
            except: None,
        });
        Ok(())
    }

    async fn set_device_trust(
        &self,
        ext: &Extensions,
        endpoint_id: String,
        trusted: bool,
        auto_login: bool,
    ) -> RpcResult<()> {
        // Either way (P4-01, P4-03): trust is a way in, and taking it away
        // ends the device's sessions.
        let (_, user) = self.recently_signed_in(ext).await?;
        let revoked = self
            .auth
            .store()
            .set_device_trust(
                user.user,
                &device_key(&endpoint_id, no_device_to_trust(trusted, auto_login))?,
                trusted,
                auto_login,
            )
            .await
            .map_err(IntoRpc::into_rpc)?;
        tracing::info!(
            user = %user.user,
            endpoint_id,
            trusted,
            auto_login,
            revoked,
            "device trust changed by its user"
        );
        Ok(())
    }

    async fn forget_device(&self, ext: &Extensions, endpoint_id: String) -> RpcResult<()> {
        // An API session is on no device, so any of the caller's may go;
        // it ends sessions there and takes away trust (P4-03).
        let (_, user) = self.recently_signed_in(ext).await?;
        let told = self.auth.profile_ticket(user.user);
        let device = device_key(&endpoint_id, PinError::NoSuchDevice)?;
        let deleted = self
            .auth
            .store()
            .delete_device(user.user, &device)
            .await
            .map_err(IntoRpc::into_rpc)?;
        told.tell(ProfileNews::Removed {
            user: user.user,
            device: Some(device.to_string()),
            except: None,
        });
        tracing::info!(user = %user.user, endpoint_id, deleted, "device deleted by its user");
        Ok(())
    }

    async fn confirm_password(&self, ext: &Extensions, password: String) -> RpcResult<()> {
        let (session, user) = self.caller(ext).await?;
        let me = self.account(user).await?;
        let source = source(ext)?;
        self.auth
            .check_password(&me.username, &password, source.as_deref())
            .await
            .map_err(IntoRpc::into_rpc)?;
        self.auth
            .store()
            .confirm_session(&session)
            .await
            .map_err(internal)
    }

    async fn device_sign_in_lookup(
        &self,
        ext: &Extensions,
        code: String,
    ) -> RpcResult<DeviceSignIn> {
        let (_, user) = self.caller(ext).await?;
        let (code, guess) = self.sign_in_code(ext, user, &code)?;
        let Some(waiting) = self.auth.sign_ins().lookup(&code) else {
            return Err(wrong_sign_in_code());
        };
        self.auth.guessed_right(guess);
        // A code is pending only once a device reached the endpoint, so
        // the endpoint's key is known; never an empty fingerprint to match.
        let server_fingerprint = self.status.fingerprint().ok_or_else(|| {
            error(
                error_code::UNAVAILABLE,
                "the server's endpoint is not up yet",
            )
        })?;
        Ok(DeviceSignIn {
            device_name: waiting.device_name,
            client_name: waiting.client_name,
            platform: waiting.platform,
            requested_at: waiting.requested_at,
            remember: waiting.remember,
            server_fingerprint,
            address: waiting.address.map(|ip| ip.to_canonical().to_string()),
            from_internet: waiting
                .address
                .is_some_and(crate::device_sign_in::from_internet),
            public_ipv6: waiting
                .address
                .is_some_and(crate::device_sign_in::public_ipv6),
        })
    }

    async fn device_sign_in_approve(
        &self,
        ext: &Extensions,
        code: String,
        remember: bool,
    ) -> RpcResult<()> {
        let (session, user) = self.recently_signed_in(ext).await?;
        let (code, guess) = self.sign_in_code(ext, user, &code)?;
        // No endpoint approves here: a web session is never the device
        // that waits.
        let claim = match self.auth.sign_ins().claim(&code, None) {
            Ok(claim) => claim,
            Err(ClaimError::Unknown | ClaimError::SameDevice) => {
                return Err(wrong_sign_in_code());
            }
        };
        self.auth.guessed_right(guess);
        match self
            .auth
            .approve_device(user.user, &session, &claim, remember)
            .await
        {
            Ok(Approval::SignedIn) => {
                tracing::info!(
                    user = %user.user,
                    device = %claim.endpoint,
                    remembered = claim.remember && remember,
                    "device sign-in approved from the web"
                );
                Ok(())
            }
            // The right code, run out while it was approved: not a guess,
            // so not counted as one.
            Ok(Approval::Expired) => Err(error(
                error_code::NO_SUCH_SIGN_IN_CODE,
                "that sign-in code ran out while it was approved",
            )),
            Err(e) => Err(internal(e)),
        }
    }

    async fn device_sign_in_deny(&self, ext: &Extensions, code: String) -> RpcResult<()> {
        let (_, user) = self.caller(ext).await?;
        let (code, guess) = self.sign_in_code(ext, user, &code)?;
        if self.auth.sign_ins().deny(&code) {
            self.auth.guessed_right(guess);
            tracing::info!(user = %user.user, "device sign-in denied from the web");
            Ok(())
        } else {
            Err(wrong_sign_in_code())
        }
    }

    async fn confirm_passkey(
        &self,
        ext: &Extensions,
        ceremony: String,
        credential: serde_json::Value,
    ) -> RpcResult<()> {
        let (session, user) = self.caller(ext).await?;
        let source = source(ext)?;
        let signed = serde_json::from_value(credential).map_err(|e| {
            error(
                error_code::INVALID_INPUT,
                format!("not what a browser's passkey signs: {e}"),
            )
        })?;
        let signer = self
            .passkeys
            .finish_confirm(&self.auth, &ceremony, &signed, source.as_deref())
            .await
            .map_err(IntoRpc::into_rpc)?;
        if signer.id != user.user {
            tracing::warn!(
                user = %user.user,
                passkey_of = %signer.username,
                "a passkey of another user's was offered as a confirmation"
            );
            return Err(SignInError::Refused.into_rpc());
        }
        self.auth
            .store()
            .confirm_session(&session)
            .await
            .map_err(internal)
    }

    async fn passkey_host(&self, ext: &Extensions) -> RpcResult<PasskeyHost> {
        self.caller(ext).await?;
        let (rp_id, origin) = self.passkeys.host().map_err(IntoRpc::into_rpc)?;
        Ok(PasskeyHost {
            rp_id: rp_id.to_owned(),
            origin: origin.to_owned(),
        })
    }

    async fn passkeys(&self, ext: &Extensions) -> RpcResult<Vec<PasskeyEntry>> {
        let (_, user) = self.caller(ext).await?;
        self.passkey_entries(user.user).await
    }

    async fn passkey_add_begin(&self, ext: &Extensions) -> RpcResult<serde_json::Value> {
        let (session, user) = self.recently_signed_in(ext).await?;
        let me = self.account(user).await?;
        let options = self
            .passkeys
            .begin_registration(self.auth.store(), &session, &me)
            .await
            .map_err(IntoRpc::into_rpc)?;
        serde_json::to_value(options).map_err(internal)
    }

    async fn passkey_add_finish(
        &self,
        ext: &Extensions,
        name: String,
        credential: serde_json::Value,
    ) -> RpcResult<PasskeyEntry> {
        let (session, user) = self.caller(ext).await?;
        let me = self.account(user).await?;
        let made = serde_json::from_value(credential).map_err(|e| {
            error(
                error_code::INVALID_INPUT,
                format!("not what a browser makes: {e}"),
            )
        })?;
        let record = self
            .passkeys
            .finish_registration(self.auth.store(), &session, &me, &name, &made)
            .await
            .map_err(IntoRpc::into_rpc)?;
        Ok(self.passkey_entry(record))
    }

    async fn passkey_rename(&self, ext: &Extensions, id: String, name: String) -> RpcResult<()> {
        let (_, user) = self.caller(ext).await?;
        Ok(self
            .auth
            .store()
            .rename_passkey(
                user.user,
                &spoolframe_protocol::CredentialId::from(id),
                &name,
            )
            .await
            .map_err(IntoRpc::into_rpc)?)
    }

    async fn password_remove(&self, ext: &Extensions) -> RpcResult<()> {
        let (session, user) = self.recently_signed_in(ext).await?;
        let me = self.account(user).await?;
        // Every other session of theirs ends, as with a new password.
        let keep = session;
        let revoked = self
            .auth
            .store()
            .remove_password(&me.username, Some(&keep))
            .await
            .map_err(IntoRpc::into_rpc)?;
        tracing::info!(username = %me.username, revoked, "password removed by its user");
        Ok(())
    }

    async fn passkey_remove(&self, ext: &Extensions, id: String) -> RpcResult<()> {
        let (_, user) = self.recently_signed_in(ext).await?;
        self.auth
            .store()
            .remove_passkey(user.user, &spoolframe_protocol::CredentialId::from(id))
            .await
            .map_err(IntoRpc::into_rpc)?;
        tracing::info!(user = %user.user, "passkey removed by its user");
        Ok(())
    }

    async fn sso_links(&self, ext: &Extensions) -> RpcResult<Vec<SsoLink>> {
        let (_, user) = self.caller(ext).await?;
        self.sso_entries(user.user).await
    }

    async fn sso_unlink(&self, ext: &Extensions, issuer: String) -> RpcResult<()> {
        let (_, user) = self.recently_signed_in(ext).await?;
        self.auth
            .store()
            .unlink_identity(user.user, &issuer)
            .await
            .map_err(IntoRpc::into_rpc)?;
        tracing::info!(user = %user.user, provider = ?self.oidc.provider_of(&issuer), "sign-in provider account unlinked by its user");
        Ok(())
    }

    async fn portable_untie(&self, ext: &Extensions, id: String) -> RpcResult<()> {
        let (_, user) = self.recently_signed_in(ext).await?;
        let me = self.account(user).await?;
        untie(self.auth.store(), me.id, &me.username, &id, "its user").await
    }

    async fn plex_link(&self, ext: &Extensions) -> RpcResult<PlexUser> {
        let me = self.me(ext).await?;
        let link = self.accounts()?.link(me.id).await.map_err(internal)?;
        Ok(self.plex_user(me, link))
    }

    async fn plex_link_begin(&self, ext: &Extensions) -> RpcResult<PlexPin> {
        let (_, user) = self.caller(ext).await?;
        let pin = self
            .accounts()?
            .begin(user.user, plex_forward(ext).as_deref())
            .await
            .map_err(IntoRpc::into_rpc)?;
        Ok(PlexPin {
            id: pin.id,
            auth_url: pin.auth_url,
            expires_in: pin.expires_in,
        })
    }

    async fn plex_link_check(&self, ext: &Extensions, id: u64) -> RpcResult<PlexLinkState> {
        let (_, user) = self.caller(ext).await?;
        Ok(
            match self
                .accounts()?
                .check(user.user, id)
                .await
                .map_err(IntoRpc::into_rpc)?
            {
                Linking::Waiting => PlexLinkState::Waiting,
                Linking::Expired => PlexLinkState::Expired,
                Linking::Linked(link) => PlexLinkState::Linked { link: link.shown() },
            },
        )
    }

    async fn plex_unlink(&self, ext: &Extensions) -> RpcResult<()> {
        let me = self.me(ext).await?;
        self.accounts()?
            .unlink(me.id, &me.username)
            .await
            .map_err(IntoRpc::into_rpc)?;
        Ok(())
    }

    async fn plex_sync_directions(&self, ext: &Extensions) -> RpcResult<Vec<PlexServerDirection>> {
        let me = self.me(ext).await?;
        let servers = self.plex_server_names().await;
        self.directions_of(crate::principal::Principal::LocalUser(me.id), &servers)
            .await
    }

    async fn plex_sync_set_direction(
        &self,
        ext: &Extensions,
        server: String,
        direction: SyncDirection,
    ) -> RpcResult<()> {
        let me = self.me(ext).await?;
        self.set_direction(
            crate::principal::Principal::LocalUser(me.id),
            &server,
            direction,
        )
        .await
    }

    async fn revoke_other_sessions(&self, ext: &Extensions) -> RpcResult<u64> {
        let (session, user) = self.caller(ext).await?;
        let revoked = self
            .auth
            .store()
            .revoke_other_sessions(user.user, &session)
            .await
            .map_err(internal)?;
        tracing::info!(
            user = %user.user,
            revoked,
            "signed out everywhere else by its user"
        );
        Ok(revoked)
    }

    async fn set_display_name(
        &self,
        ext: &Extensions,
        display_name: Option<String>,
    ) -> RpcResult<UserInfo> {
        let (_, user) = self.caller(ext).await?;
        self.auth
            .store()
            .set_display_name(user.user, display_name.as_deref())
            .await
            .map_err(IntoRpc::into_rpc)?;
        Ok(self.info(self.account(user).await?))
    }

    async fn track_preferences(&self, ext: &Extensions) -> RpcResult<TrackPreferencesInfo> {
        let (_, user) = self.caller(ext).await?;
        let preferences = self
            .auth
            .store()
            .track_preferences(Principal::LocalUser(user.user))
            .await
            .map_err(internal)?;
        Ok(TrackPreferencesInfo {
            preferences,
            ocr_offered: !self.status.ocr_languages().is_empty(),
        })
    }

    async fn set_track_preferences(
        &self,
        ext: &Extensions,
        preferences: TrackPreferences,
    ) -> RpcResult<()> {
        let (_, user) = self.caller(ext).await?;
        self.auth
            .store()
            .set_track_preferences(Principal::LocalUser(user.user), &preferences)
            .await
            .map_err(internal)
    }

    async fn recently_played_preferences(
        &self,
        ext: &Extensions,
    ) -> RpcResult<RecentlyPlayedPreferences> {
        let (_, user) = self.caller(ext).await?;
        self.auth
            .store()
            .recently_played_preferences(Principal::LocalUser(user.user))
            .await
            .map_err(internal)
    }

    async fn set_recently_played_preferences(
        &self,
        ext: &Extensions,
        preferences: RecentlyPlayedPreferences,
    ) -> RpcResult<()> {
        let (_, user) = self.caller(ext).await?;
        self.auth
            .store()
            .set_recently_played_preferences(Principal::LocalUser(user.user), &preferences)
            .await
            .map_err(internal)
    }

    async fn track_overrides(&self, ext: &Extensions) -> RpcResult<Vec<TrackOverrideEntry>> {
        let (_, user) = self.caller(ext).await?;
        let overrides = self
            .auth
            .store()
            .track_overrides(Principal::LocalUser(user.user))
            .await
            .map_err(internal)?;
        // One wait for all the titles: a list of overrides is not held up
        // by Plex being down.
        let until = tokio::time::Instant::now() + TITLE_WAIT;
        // Titled as the caller's own catalog serves them (P9-12): one in
        // a library not shared with them is listed by its id alone.
        let hidden = self.hidden_from_user(Principal::LocalUser(user.user)).await;
        let titled = async {
            let mut entries = Vec::with_capacity(overrides.len());
            for (scope, picked) in overrides {
                entries.push(TrackOverrideEntry {
                    title: self.title_of(&scope, until).await,
                    id: scope.to_string(),
                    audio: picked.audio.map(|a| AudioPick {
                        language: a.language,
                        role: a.role,
                    }),
                    subtitle: picked.subtitle.map(|s| match s {
                        SubtitleChoice::Track { language, role } => {
                            SubtitlePick::Track { language, role }
                        }
                        SubtitleChoice::Off => SubtitlePick::Off,
                    }),
                });
            }
            entries
        };
        Ok(crate::catalog::scope::within(hidden, titled).await)
    }

    async fn clear_track_override(&self, ext: &Extensions, id: String) -> RpcResult<()> {
        let (_, user) = self.caller(ext).await?;
        // Text that is no media id has no override kept under it.
        let Ok(id) = id.parse::<spoolframe_types::MediaId>() else {
            return Ok(());
        };
        self.auth
            .store()
            .clear_track_override(Principal::LocalUser(user.user), &id)
            .await
            .map_err(internal)
    }

    async fn next_up_blocks(&self, ext: &Extensions) -> RpcResult<Vec<NextUpBlockEntry>> {
        let (_, user) = self.caller(ext).await?;
        let principal = Principal::LocalUser(user.user);
        let blocks = self
            .auth
            .store()
            .next_up_blocks(principal)
            .await
            .map_err(internal)?;
        // Titles as the caller's own catalog serves them (P9-12): a show
        // in a library no longer shared with them is listed by its id,
        // so they can still lift the block, but not named.
        let hidden = self.hidden_from_user(principal).await;
        // One wait for all the titles, as the track overrides have: the
        // list is not held up by Plex being down.
        let until = tokio::time::Instant::now() + TITLE_WAIT;
        let titled = async {
            let mut entries = Vec::with_capacity(blocks.len());
            for (id, blocked_at) in blocks {
                entries.push(NextUpBlockEntry {
                    title: self.title_of(&id, until).await,
                    id: id.to_string(),
                    blocked_at,
                });
            }
            entries
        };
        Ok(crate::catalog::scope::within(hidden, titled).await)
    }

    async fn unblock_next_up(&self, ext: &Extensions, id: String) -> RpcResult<()> {
        let (_, user) = self.caller(ext).await?;
        let principal = Principal::LocalUser(user.user);
        let show = id
            .parse::<spoolframe_types::MediaId>()
            .ok()
            .filter(|show| show.is_show())
            .ok_or_else(|| error(error_code::INVALID_INPUT, format!("{id} is not a show")))?;
        match &self.watch {
            // Through the watch state, which drops the person's kept Next
            // up and tells their devices, as an app's unblock does.
            Some(watch) => watch
                .unblock_show(principal, &show, None)
                .await
                .map_err(internal),
            None => self
                .auth
                .store()
                .unblock_next_up(principal, &show)
                .await
                .map_err(internal),
        }
    }

    async fn revoke_session(&self, ext: &Extensions, id: String) -> RpcResult<()> {
        let (_, user) = self.caller(ext).await?;
        // Only among the caller's own: anyone else's is not found.
        let sessions = self
            .auth
            .store()
            .list_sessions(user.user)
            .await
            .map_err(internal)?;
        let Some(session) = sessions
            .into_iter()
            .find(|s| session_id(&s.token_hash) == id)
        else {
            return Err(error(error_code::NO_SUCH_SESSION, "no such session"));
        };
        self.auth
            .store()
            .revoke_session(&session.token_hash)
            .await
            .map_err(internal)
    }

    async fn connected_apps(&self, ext: &Extensions) -> RpcResult<Vec<ConnectedApp>> {
        let (_, user) = self.caller(ext).await?;
        let grants = self
            .auth
            .store()
            .oauth_grants(Some(user.user))
            .await
            .map_err(internal)?;
        Ok(grants.into_iter().map(connected_app).collect())
    }

    async fn revoke_connected_app(&self, ext: &Extensions, id: String) -> RpcResult<()> {
        let (_, user) = self.caller(ext).await?;
        // Only among the caller's own: anyone else's is not found.
        let grant = self
            .auth
            .store()
            .oauth_grant(&id.as_str().into())
            .await
            .map_err(internal)?
            .filter(|g| g.user == user.user)
            .ok_or_else(no_such_app)?;
        self.revoke_app(&user, grant).await
    }

    async fn playlists(&self, ext: &Extensions) -> RpcResult<Vec<PlaylistInfo>> {
        let (_, user) = self.caller(ext).await?;
        self.my_playlists(user).await
    }

    async fn playlist(
        &self,
        ext: &Extensions,
        id: String,
        offset: u32,
        limit: u32,
    ) -> RpcResult<PlaylistDetail> {
        let (_, user) = self.caller(ext).await?;
        self.my_playlist(user, &id, offset, limit).await
    }

    async fn playlist_create(
        &self,
        ext: &Extensions,
        playlist: NewPlaylist,
    ) -> RpcResult<PlaylistInfo> {
        let (_, user) = self.caller(ext).await?;
        self.create_playlist(user, playlist).await
    }

    async fn playlist_update(
        &self,
        ext: &Extensions,
        id: String,
        changes: PlaylistChanges,
    ) -> RpcResult<PlaylistInfo> {
        let (_, user) = self.caller(ext).await?;
        self.update_playlist(user, &id, changes).await
    }

    async fn playlist_edit(
        &self,
        ext: &Extensions,
        id: String,
        revision: u64,
        edits: Vec<PlaylistEditOp>,
    ) -> RpcResult<u64> {
        let (_, user) = self.caller(ext).await?;
        self.edit_playlist(user, &id, revision, edits).await
    }

    async fn playlist_delete(&self, ext: &Extensions, id: String) -> RpcResult<()> {
        let (_, user) = self.caller(ext).await?;
        self.delete_playlist(user, &id).await
    }

    async fn playlist_remove_art(&self, ext: &Extensions, id: String) -> RpcResult<PlaylistInfo> {
        let (_, user) = self.caller(ext).await?;
        self.remove_playlist_art(user, &id).await
    }

    async fn playlist_share_candidates(&self, ext: &Extensions) -> RpcResult<Vec<ShareableUser>> {
        let (_, user) = self.caller(ext).await?;
        self.share_candidates(user).await
    }

    async fn playlist_plex_import(
        &self,
        ext: &Extensions,
        dry_run: bool,
    ) -> RpcResult<PlexPlaylistImport> {
        let (_, user) = self.caller(ext).await?;
        self.import_plex_playlists(user, dry_run).await
    }

    async fn like(&self, ext: &Extensions, items: Vec<String>) -> RpcResult<PlaylistInfo> {
        let (_, user) = self.caller(ext).await?;
        self.like_items(user, items, true).await
    }

    async fn unlike(&self, ext: &Extensions, items: Vec<String>) -> RpcResult<PlaylistInfo> {
        let (_, user) = self.caller(ext).await?;
        self.like_items(user, items, false).await
    }
}

#[async_trait]
impl AdminApiServer for AdminApi {
    async fn setup(&self, ext: &Extensions, request: SetupRequest) -> RpcResult<LoggedIn> {
        self.setup_code(ext, &request.code)?;
        let phc = hash_password(&request.password)
            .await
            .map_err(IntoRpc::into_rpc)?;
        let user = self
            .auth
            .store()
            .add_first_admin(&request.username, &phc)
            .await
            .map_err(IntoRpc::into_rpc)?;
        let token = self
            .auth
            .open_api_session(user, SignedInWith::Password)
            .await
            .map_err(internal)?;
        tracing::info!(username = %request.username, "first admin created");
        Ok(LoggedIn {
            token: token.expose().to_owned(),
            username: normalize_username(&request.username).map_err(IntoRpc::into_rpc)?,
            role: Role::Admin,
            password_change_required: false,
        })
    }

    async fn setup_passkey_begin(
        &self,
        ext: &Extensions,
        request: PasskeySetupBegin,
    ) -> RpcResult<PasskeyChallenge> {
        self.setup_code(ext, &request.code)?;
        // Refused now rather than after the browser's prompt: a passkey
        // made for nothing stays on the device.
        if !self.setup_open().await? {
            return Err(UserError::AlreadySetUp.into_rpc());
        }
        let username = normalize_username(&request.username).map_err(IntoRpc::into_rpc)?;
        let (ceremony, options) = self
            .passkeys
            .begin_setup(&username)
            .map_err(IntoRpc::into_rpc)?;
        Ok(PasskeyChallenge {
            ceremony,
            options: serde_json::to_value(options).map_err(internal)?,
        })
    }

    async fn setup_passkey_finish(
        &self,
        ext: &Extensions,
        request: PasskeySetupFinish,
    ) -> RpcResult<LoggedIn> {
        // Again here: a request begun with the code does not outlive it.
        self.setup_code(ext, &request.code)?;
        let made = serde_json::from_value(request.credential).map_err(|e| {
            error(
                error_code::INVALID_INPUT,
                format!("not what a browser makes: {e}"),
            )
        })?;
        // Before the request is used up: a name can be typed again.
        let name = passkey_name(&request.name).map_err(IntoRpc::into_rpc)?;
        let passkey = self
            .passkeys
            .finish_setup(&request.ceremony, &made)
            .map_err(IntoRpc::into_rpc)?;
        let user = self
            .auth
            .store()
            .add_first_admin_with_passkey(
                &passkey.username,
                NewPasskey {
                    handle: &passkey.handle,
                    credential_id: &spoolframe_protocol::CredentialId::from(passkey.credential_id),
                    name,
                    credential: &passkey.credential,
                    rp_id: &passkey.rp_id,
                },
            )
            .await
            .map_err(IntoRpc::into_rpc)?;
        let token = self
            .auth
            .open_api_session(user, SignedInWith::Passkey)
            .await
            .map_err(internal)?;
        tracing::info!(
            username = %passkey.username,
            passkey = name,
            rp_id = %passkey.rp_id,
            "first admin created, with a passkey and no password"
        );
        Ok(LoggedIn {
            token: token.expose().to_owned(),
            username: passkey.username,
            role: Role::Admin,
            password_change_required: false,
        })
    }

    async fn user_list(&self, ext: &Extensions) -> RpcResult<Vec<UserInfo>> {
        self.admin(ext).await?;
        self.users().await
    }

    async fn user_add(&self, ext: &Extensions, user: NewUser) -> RpcResult<UserInfo> {
        match user.role {
            Role::Admin => self.recent_admin(ext).await?,
            _ => self.admin(ext).await?,
        };
        if user.role == Role::Unknown {
            return Err(error(error_code::INVALID_INPUT, "use admin or consumer"));
        }
        let phc = hash_password(&user.password)
            .await
            .map_err(IntoRpc::into_rpc)?;
        self.auth
            .store()
            .add_user(
                &user.username,
                user.display_name.as_deref(),
                &phc,
                user.role,
            )
            .await
            .map_err(IntoRpc::into_rpc)?;
        tracing::info!(username = %user.username, role = %user.role, "user added");
        self.user_info(&user.username).await
    }

    async fn user_set_password(&self, ext: &Extensions, credentials: Credentials) -> RpcResult<()> {
        let (session, _) = self.recent_admin_session(ext).await?;
        let phc = hash_password(&credentials.password)
            .await
            .map_err(IntoRpc::into_rpc)?;
        // Every session of theirs ends; the admin's own is kept, which is
        // one of theirs only when they reset their own password.
        let keep = session;
        let revoked = self
            .auth
            .store()
            .set_password(&credentials.username, &phc, Some(&keep))
            .await
            .map_err(IntoRpc::into_rpc)?;
        tracing::info!(username = %credentials.username, revoked, "password set by an admin");
        Ok(())
    }

    async fn user_reset_password(
        &self,
        ext: &Extensions,
        username: String,
    ) -> RpcResult<OneTimePassword> {
        let admin = self.recent_admin(ext).await?;
        let by = self.account(admin).await?;
        if normalize_username(&username).map_err(IntoRpc::into_rpc)? == by.username {
            return Err(error(
                error_code::INVALID_INPUT,
                "change your own password in My profile",
            ));
        }
        let password = crate::auth::one_time_password().map_err(internal)?;
        let phc = hash_password(&password).await.map_err(IntoRpc::into_rpc)?;
        let expires_at = self.auth.store().now() + crate::auth::ONE_TIME_PASSWORD.as_secs() as i64;
        let reset = self
            .auth
            .store()
            .reset_password(&username, &phc, expires_at)
            .await
            .map_err(IntoRpc::into_rpc)?;
        tracing::info!(
            %username,
            by = %by.username,
            revoked = reset.revoked,
            untrusted = reset.untrusted,
            expires_at,
            "password reset to a one-time one by an admin"
        );
        Ok(OneTimePassword {
            password,
            expires_at,
            revoked_sessions: reset.revoked,
            untrusted_devices: reset.untrusted,
        })
    }

    async fn user_set_role(
        &self,
        ext: &Extensions,
        username: String,
        role: Role,
    ) -> RpcResult<UserInfo> {
        match role {
            Role::Admin => self.recent_admin(ext).await?,
            _ => self.admin(ext).await?,
        };
        if role == Role::Unknown {
            return Err(error(error_code::INVALID_INPUT, "use admin or consumer"));
        }
        self.auth
            .store()
            .set_role(&username, role)
            .await
            .map_err(IntoRpc::into_rpc)?;
        tracing::info!(%username, %role, "role changed");
        self.user_info(&username).await
    }

    async fn user_disable(&self, ext: &Extensions, username: String) -> RpcResult<u64> {
        self.admin(ext).await?;
        self.disable(&username).await
    }

    async fn user_enable(&self, ext: &Extensions, username: String) -> RpcResult<()> {
        self.admin(ext).await?;
        Ok(self
            .auth
            .store()
            .enable_user(&username)
            .await
            .map_err(IntoRpc::into_rpc)?)
    }

    async fn user_delete(&self, ext: &Extensions, username: String) -> RpcResult<()> {
        let admin = self.recent_admin(ext).await?;
        let by = self.account(admin).await?;
        let user = self.record(&username).await?;
        if user.id == by.id {
            return Err(error(
                error_code::INVALID_INPUT,
                "you cannot delete yourself; another admin can",
            ));
        }
        // Checked again as it is deleted; here so nothing goes first.
        self.auth
            .store()
            .check_admin_kept(user.id, &user.username)
            .await
            .map_err(IntoRpc::into_rpc)?;
        let told = self.auth.profile_ticket(user.id);
        // Their playlists go in the same transaction, so a delete refused
        // or failed leaves every one; whoever saw one is told once it is
        // done.
        let deleted = self
            .auth
            .store()
            .delete_user(&username)
            .await
            .map_err(IntoRpc::into_rpc)?;
        told.tell(ProfileNews::Removed {
            user: deleted.id,
            device: None,
            except: None,
        });
        if let Some(library) = &self.library {
            library
                .playlists
                .deleted_with_owner(&deleted.playlists)
                .await;
        }
        if let Some(downloads) = &self.downloads
            && let Err(e) = downloads.deleted(&deleted.downloads).await
        {
            tracing::warn!(error = %e, "cannot let go of a deleted user's downloads");
        }
        // The config's own link is not a user's to lose.
        if let Some(accounts) = &self.accounts
            && let Err(e) = accounts.unlink(deleted.id, &by.username).await
            && !matches!(e, LinkError::ByConfig)
        {
            tracing::warn!(error = %e, "cannot unlink a deleted user's Plex account");
        }
        tracing::info!(
            %username,
            by = %by.username,
            downloads = deleted.downloads.len(),
            "user deleted"
        );
        Ok(())
    }

    async fn user_clear_pin(&self, ext: &Extensions, username: String) -> RpcResult<()> {
        self.recent_admin(ext).await?;
        let user = self.record(&username).await?;
        let told = self.auth.profile_ticket(user.id);
        self.auth
            .store()
            .clear_pin(user.id)
            .await
            .map_err(internal)?;
        told.tell(ProfileNews::PinChanged {
            user: user.id,
            required: false,
            device: None,
            except: None,
        });
        tracing::info!(%username, "PIN cleared by an admin");
        Ok(())
    }

    async fn user_devices(
        &self,
        ext: &Extensions,
        username: String,
    ) -> RpcResult<Vec<DeviceEntry>> {
        self.admin(ext).await?;
        let user = self.record(&username).await?;
        let devices = self
            .auth
            .store()
            .user_devices(user.id)
            .await
            .map_err(internal)?;
        Ok(devices.into_iter().map(device).collect())
    }

    async fn user_set_pin_required(
        &self,
        ext: &Extensions,
        username: String,
        endpoint_id: String,
        required: bool,
    ) -> RpcResult<()> {
        // Asking for the PIN guards the device more; no longer asking
        // does not, as for `me.setPinRequired`.
        if required {
            self.admin(ext).await?;
        } else {
            self.recent_admin(ext).await?;
        }
        let user = self.record(&username).await?;
        let told = self.auth.profile_ticket(user.id);
        let device = device_key(&endpoint_id, PinError::NoSuchDevice)?;
        self.auth
            .store()
            .set_pin_required(user.id, &device, required)
            .await
            .map_err(IntoRpc::into_rpc)?;
        // That device relocks, or stops asking, now; their others are as
        // they were.
        told.tell(ProfileNews::PinChanged {
            user: user.id,
            required,
            device: Some(device.to_string()),
            except: None,
        });
        tracing::info!(%username, endpoint_id, required, "PIN requirement changed by an admin");
        Ok(())
    }

    async fn user_set_device_trust(
        &self,
        ext: &Extensions,
        username: String,
        endpoint_id: String,
        trusted: bool,
        auto_login: bool,
    ) -> RpcResult<()> {
        self.recent_admin(ext).await?;
        let user = self.record(&username).await?;
        let revoked = self
            .auth
            .store()
            .set_device_trust(
                user.id,
                &device_key(&endpoint_id, no_device_to_trust(trusted, auto_login))?,
                trusted,
                auto_login,
            )
            .await
            .map_err(IntoRpc::into_rpc)?;
        tracing::info!(
            %username,
            endpoint_id,
            trusted,
            auto_login,
            revoked,
            "device trust changed by an admin"
        );
        Ok(())
    }

    async fn user_forget_device(
        &self,
        ext: &Extensions,
        username: String,
        endpoint_id: String,
    ) -> RpcResult<()> {
        self.recent_admin(ext).await?;
        let user = self.record(&username).await?;
        let told = self.auth.profile_ticket(user.id);
        let device = device_key(&endpoint_id, PinError::NoSuchDevice)?;
        let deleted = self
            .auth
            .store()
            .delete_device(user.id, &device)
            .await
            .map_err(IntoRpc::into_rpc)?;
        told.tell(ProfileNews::Removed {
            user: user.id,
            device: Some(device.to_string()),
            except: None,
        });
        tracing::info!(%username, endpoint_id, deleted, "device deleted by an admin");
        Ok(())
    }

    async fn user_sessions(
        &self,
        ext: &Extensions,
        username: String,
    ) -> RpcResult<Vec<SessionEntry>> {
        let (session, _) = self.admin_session(ext).await?;
        self.sessions_of(&username, &session).await
    }

    async fn user_revoke_session(
        &self,
        ext: &Extensions,
        username: String,
        id: String,
    ) -> RpcResult<()> {
        self.admin(ext).await?;
        self.end_session_of(&username, &id).await
    }

    async fn user_passkeys(
        &self,
        ext: &Extensions,
        username: String,
    ) -> RpcResult<Vec<PasskeyEntry>> {
        self.admin(ext).await?;
        let user = self.record(&username).await?;
        self.passkey_entries(user.id).await
    }

    async fn user_remove_password(&self, ext: &Extensions, username: String) -> RpcResult<()> {
        let (session, _) = self.recent_admin_session(ext).await?;
        // Their own sessions but this one, when an admin takes their own.
        let keep = session;
        let revoked = self
            .auth
            .store()
            .remove_password(&username, Some(&keep))
            .await
            .map_err(IntoRpc::into_rpc)?;
        tracing::info!(%username, revoked, "password removed by an admin");
        Ok(())
    }

    async fn user_remove_passkey(
        &self,
        ext: &Extensions,
        username: String,
        id: String,
    ) -> RpcResult<()> {
        self.recent_admin(ext).await?;
        let user = self.record(&username).await?;
        self.auth
            .store()
            .remove_passkey(user.id, &spoolframe_protocol::CredentialId::from(id))
            .await
            .map_err(IntoRpc::into_rpc)?;
        tracing::info!(%username, "passkey removed by an admin");
        Ok(())
    }

    async fn user_sso_links(&self, ext: &Extensions, username: String) -> RpcResult<Vec<SsoLink>> {
        self.admin(ext).await?;
        let user = self.record(&username).await?;
        self.sso_entries(user.id).await
    }

    async fn user_sso_unlink(
        &self,
        ext: &Extensions,
        username: String,
        issuer: String,
    ) -> RpcResult<()> {
        self.recent_admin(ext).await?;
        let user = self.record(&username).await?;
        self.auth
            .store()
            .unlink_identity(user.id, &issuer)
            .await
            .map_err(IntoRpc::into_rpc)?;
        tracing::info!(%username, provider = ?self.oidc.provider_of(&issuer), "sign-in provider account unlinked by an admin");
        Ok(())
    }

    async fn user_untie(&self, ext: &Extensions, username: String, id: String) -> RpcResult<()> {
        self.recent_admin(ext).await?;
        let user = self.record(&username).await?;
        untie(self.auth.store(), user.id, &user.username, &id, "an admin").await
    }

    async fn sso_set_client_secret(
        &self,
        ext: &Extensions,
        provider: String,
        secret: Option<String>,
    ) -> RpcResult<()> {
        let (settings, by) = self.settings_as_recent_admin(ext, true).await?;
        let config = settings.layers().config().map_err(internal)?;
        let value = secret
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let Some(p) = config.auth.oidc.iter().find(|p| p.name.trim() == provider) else {
            return Err(OidcError::NoSuchProvider(provider).into_rpc());
        };
        if let Some(file) = &p.client_secret_file {
            return Err(error(
                error_code::SETTING_LOCKED,
                format!(
                    "{provider}'s client secret is read from {}, as the config file says",
                    file.display()
                ),
            ));
        }
        if p.client_secret.is_some() {
            return Err(error(
                error_code::SETTING_LOCKED,
                format!("{provider}'s client secret is its client_secret setting"),
            ));
        }
        let name = p.secret_name();
        // Off the async threads, as sign-in reads it: sealing it may ask
        // the TPM for the master key.
        settings
            .off_task(move |s| async move {
                match value {
                    Some(value) => s.secrets().set(&name, &value).await,
                    None => s.secrets().remove(&name).await.map(drop),
                }
            })
            .await
            .map_err(internal)?;
        // Never the secret: only that it changed, and who changed it.
        tracing::info!(
            by,
            provider,
            set = secret.is_some(),
            "sign-in provider client secret changed"
        );
        Ok(())
    }

    async fn sso_forget_unused_client_secret(
        &self,
        ext: &Extensions,
        provider: String,
    ) -> RpcResult<bool> {
        let (settings, by) = self.settings_as_recent_admin(ext, true).await?;
        let config = settings.layers().config().map_err(internal)?;
        let name = crate::oidc::oidc_secret_name(&provider);
        if name == crate::oidc::oidc_secret_name("") {
            return Err(OidcError::NoSuchProvider(provider).into_rpc());
        }
        // Read now, not when the caller's change was made: a provider
        // made since under this key (another admin's) keeps its secret.
        let read = config.auth.oidc.iter().any(|p| {
            p.secret_name() == name && p.client_secret_file.is_none() && p.client_secret.is_none()
        });
        if read {
            return Ok(false);
        }
        let removed = settings
            .off_task(move |s| async move { s.secrets().remove(&name).await })
            .await
            .map_err(internal)?;
        if removed {
            tracing::info!(
                by,
                provider,
                "unused sign-in provider client secret deleted"
            );
        }
        Ok(removed)
    }

    async fn plex_status(&self, ext: &Extensions) -> RpcResult<PlexStatus> {
        self.admin(ext).await?;
        let mut status = libraries::plex_status(&*self.plex()?).await;
        if let Some(settings) = &self.settings {
            settings.mark_served(FIRST_PLEX_SERVER, &mut status);
        }
        Ok(status)
    }

    async fn plex_check_paths(
        &self,
        ext: &Extensions,
        library: Option<String>,
    ) -> RpcResult<PathCheckRun> {
        self.admin(ext).await?;
        let composite = self.plex.composite();
        let plex = self.plex()?;
        let reports = plex
            .check_paths(library.as_deref(), Scope::All)
            .await
            .map_err(|e| match e {
                spoolframe_catalog::CatalogError::NotFound(what) => {
                    error(error_code::INVALID_INPUT, format!("no {what}"))
                }
                other => error(error_code::UNAVAILABLE, other.to_string()),
            })?;
        let failures = |f: spoolframe_plex::check::Failures| PathFailures {
            count: f.count,
            examples: f.examples,
        };
        // Each library's catalog pages list this check (P3-16).
        if let Some(composite) = &composite {
            for r in &reports {
                let Ok(local) =
                    spoolframe_types::LibraryId::new(spoolframe_types::Namespace::Plex, &r.section)
                else {
                    continue;
                };
                let library = crate::catalog::ids::library(FIRST_PLEX_SERVER, local);
                let check = spoolframe_catalog::LibraryCheck {
                    ok: r.ok,
                    missing: r.missing.clone(),
                };
                self.checks.record(composite, &library.to_string(), check);
            }
        }
        let run = PathCheckRun {
            at: self.auth.store().now(),
            reports: reports
                .into_iter()
                .map(|r| PathReport {
                    library: r.library,
                    ok: r.ok,
                    no_mapping: failures(r.no_mapping),
                    unreadable: failures(r.unreadable),
                })
                .collect(),
        };
        // Only a check of every library stands for the page's.
        if library.is_none() {
            match plex.paths_basis().await {
                Ok(basis) => self.checks.keep_run(&basis, run.clone()).await,
                Err(e) => tracing::warn!(error = %e, "cannot keep the path check"),
            }
        }
        Ok(run)
    }

    /// Server › Media paths' last check, while the mappings and the
    /// served libraries' folders are what it read. Plex is asked for the
    /// folders; without an answer, nothing says the check still stands.
    async fn plex_last_path_check(&self, ext: &Extensions) -> RpcResult<Option<PathCheckRun>> {
        self.admin(ext).await?;
        let Some(plex) = self.plex.plex() else {
            return Ok(None);
        };
        Ok(match plex.paths_basis().await {
            Ok(basis) => self.checks.last_run(&basis),
            Err(e) => {
                tracing::debug!(error = %e, "cannot tell whether the last path check stands");
                None
            }
        })
    }

    async fn server_status(&self, ext: &Extensions) -> RpcResult<ServerStatus> {
        self.admin(ext).await?;
        let mut status = self.status.status();
        status.secret_sealing = self.secret_sealing().await?;
        Ok(status)
    }

    async fn dns_record(&self, ext: &Extensions, domain: String) -> RpcResult<DnsRecord> {
        use spoolframe_protocol::dns_record;
        self.admin(ext).await?;
        let domain = dns_record::domain(&domain)
            .map_err(|e| error(error_code::INVALID_INPUT, e.to_string()))?;
        let Some(descriptor) = self.status.descriptor() else {
            return Err(error(
                error_code::UNAVAILABLE,
                "the server is starting: try again in a moment",
            ));
        };
        Ok(DnsRecord {
            name: dns_record::record_name(&domain),
            value: descriptor.record(),
            ttl: dns_record::TESTING_TTL,
            zone_line: descriptor.zone_line(&domain),
            domain,
        })
    }

    async fn backup_create(
        &self,
        ext: &Extensions,
        password: Option<String>,
    ) -> RpcResult<BackupMade> {
        let user = self.recent_admin(ext).await?;
        let backups = self.backups()?;
        let given = match password {
            Some(given) => {
                let given = zeroize::Zeroizing::new(given);
                if let Some(why) = crate::backup::archive::weak_password(&given) {
                    return Err(error(error_code::INVALID_INPUT, why));
                }
                Some(given)
            }
            None => None,
        };
        // The same admin calling again (the web's call gave up waiting)
        // gets the backup begun for them, and its generated password.
        let made = backups
            .make_or_join(&user.user.to_string(), &self.status.name.get(), given)
            .await;
        let made = match made {
            Ok(made) => made,
            Err(e @ crate::backup::BackupError::Busy) => {
                return Err(error(error_code::UNAVAILABLE, e.to_string()));
            }
            Err(e) => {
                tracing::error!(error = %e, "cannot make a backup");
                self.audit_web_as(user.user, "backup.create", None, &e.to_string())
                    .await;
                return Err(error(
                    jsonrpsee::types::error::INTERNAL_ERROR_CODE,
                    format!("cannot make the backup: {e}"),
                ));
            }
        };
        let crate::backup::ready::ForCall {
            made,
            generated,
            again,
        } = made;
        if !again {
            tracing::info!(by = %user.user, file = %made.file_name, size = made.size, "a backup was made");
            self.audit_web(user.user, "backup.create", &made.file_name)
                .await;
        }
        Ok(BackupMade {
            download: made.download,
            file_name: made.file_name,
            size: made.size,
            password: generated.map(|password| password.to_string()),
        })
    }

    async fn backup_nudge(&self, ext: &Extensions) -> RpcResult<BackupNudge> {
        let user = self.admin(ext).await?;
        let store = self.auth.store();
        let saved = match self.endpoint_id().await? {
            Some(id) => Some(store.key_saved(&id).await.map_err(internal)?),
            None => None,
        };
        let sealing_waits = self
            .secret_sealing_given(Some(saved.flatten().is_some()))
            .await?
            == Some(spoolframe_admin_api::SecretSealing::WaitingForKeySaved);
        let Some(saved) = saved else {
            // No key yet: nothing to save.
            return Ok(BackupNudge {
                show: false,
                saved_at: None,
                saved_by: None,
                sealing_waits,
            });
        };
        // Put off or not, a saved key shows no banner.
        let show = match saved {
            Some(_) => false,
            None => !store.nudge_put_off(user.user).await.map_err(internal)?,
        };
        Ok(BackupNudge {
            show,
            saved_at: saved.map(|s| s.at),
            saved_by: saved.map(|s| match s.by {
                crate::store::key_saved::SavedBy::Backup => KeySavedBy::Backup,
                crate::store::key_saved::SavedBy::Phrase => KeySavedBy::Phrase,
            }),
            sealing_waits,
        })
    }

    async fn backup_nudge_later(&self, ext: &Extensions) -> RpcResult<()> {
        let user = self.admin(ext).await?;
        self.auth
            .store()
            .nudge_later(user.user)
            .await
            .map_err(internal)
    }

    async fn recovery_phrase(&self, ext: &Extensions) -> RpcResult<RecoveryPhrase> {
        let user = self.recent_admin(ext).await?;
        let backups = self.backups()?;
        let (state_dir, keys) = (backups.state_dir().to_owned(), backups.keys().clone());
        let key = crate::files::run_blocking(move || {
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            let key = crate::identity::load_existing(&state_dir, &keys);
            key
        })
        .await
        .map_err(internal)?
        .ok_or_else(|| error(error_code::NOT_CONFIGURED, "the server has no key yet"))?;
        let words = crate::backup::phrase::words(&key);
        self.audit_web(user.user, "recovery_phrase.show", &key.public().to_string())
            .await;
        Ok(RecoveryPhrase {
            words: words.to_vec(),
            server_id: self.status.server_id.to_string(),
            fingerprint: crate::identity::fingerprint(&key),
            endpoint_id: key.public().to_string(),
            server_name: self.status.name.get(),
        })
    }

    async fn recovery_phrase_saved(&self, ext: &Extensions) -> RpcResult<()> {
        let user = self.recent_admin(ext).await?;
        let id = self
            .endpoint_id()
            .await?
            .ok_or_else(|| error(error_code::NOT_CONFIGURED, "the server has no key yet"))?;
        self.auth
            .store()
            .mark_key_saved(&id, crate::store::key_saved::SavedBy::Phrase)
            .await
            .map_err(internal)?;
        tracing::info!(by = %user.user, "an admin confirmed the recovery phrase is saved");
        self.audit_web(user.user, "recovery_phrase.saved", &id.to_string())
            .await;
        Ok(())
    }

    async fn backup_saved(&self, ext: &Extensions) -> RpcResult<()> {
        let user = self.recent_admin(ext).await?;
        let backups = self.backups()?;
        let by = user.user.to_string();
        // The key in the file this admin downloaded whole, and only while
        // it is still the server's: never the key of the moment, which an
        // `identity new` may have changed since.
        let id = backups
            .downloaded_current(&by)
            .await
            .map_err(internal)?
            .ok_or_else(|| {
                error(
                    error_code::NO_SUCH_LINK,
                    "no backup of the server's key was downloaded whole by this admin since it \
                     started: download one first",
                )
            })?;
        self.auth
            .store()
            .mark_key_saved(&id, crate::store::key_saved::SavedBy::Backup)
            .await
            .map_err(internal)?;
        backups.forget_downloaded(&by);
        tracing::info!(by = %user.user, "an admin confirmed a backup is saved");
        self.audit_web(user.user, "backup.saved", &id.to_string())
            .await;
        Ok(())
    }

    async fn plex_watch_sync(
        &self,
        ext: &Extensions,
        username: Option<String>,
        dry_run: bool,
    ) -> RpcResult<Vec<PlexSyncReport>> {
        self.admin(ext).await?;
        let Some(sync) = &self.plex_sync else {
            return Err(error(
                error_code::NOT_CONFIGURED,
                "this server does not sync watch state with Plex",
            ));
        };
        let report = |user: UserRecord, r: crate::plex_sync::Report| PlexSyncReport {
            username: user.username,
            pulled: r.pulled,
            pushed: r.pushed,
            failed: r.failed,
            skipped: r.skipped,
            notes: r.notes,
        };
        if let Some(username) = username {
            let user = self.record(&username).await?;
            let done = sync.run(user.id, dry_run).await.map_err(|e| match e {
                SyncError::NotLinked => error(
                    error_code::NOT_CONFIGURED,
                    format!("{} has not linked a Plex account", user.username),
                ),
                SyncError::Plex(e) => error(error_code::UNAVAILABLE, e.to_string()),
                SyncError::Store(_) | SyncError::Link(_) => internal(e),
            })?;
            return Ok(vec![report(user, done)]);
        }
        // Everyone linked, in turn; one who fails does not stop the rest.
        let mut reports = Vec::new();
        for (user, link) in self.accounts()?.users().await.map_err(IntoRpc::into_rpc)? {
            if link.is_none() {
                continue;
            }
            match sync.run(user.id, dry_run).await {
                Ok(done) => reports.push(report(user, done)),
                Err(e) => reports.push(PlexSyncReport {
                    username: user.username,
                    notes: vec![format!("Not synced: {e}")],
                    ..PlexSyncReport::default()
                }),
            }
        }
        Ok(reports)
    }

    async fn plex_sync_overview(&self, ext: &Extensions) -> RpcResult<PlexSyncOverview> {
        self.admin(ext).await?;
        let users = self.accounts()?.users().await.map_err(IntoRpc::into_rpc)?;
        let interval = self
            .plex_sync
            .as_ref()
            .map_or(crate::config::WatchSyncConfig::DEFAULT_INTERVAL, |s| {
                s.interval()
            });
        let servers = self.plex_server_names().await;
        let mut shown = Vec::with_capacity(users.len());
        for (user, link) in users {
            let principal = crate::principal::Principal::LocalUser(user.id);
            let mut entry = self.plex_user(user, link);
            entry.directions = self.directions_of(principal, &servers).await?;
            shown.push(entry);
        }
        Ok(PlexSyncOverview {
            interval_secs: interval.as_secs(),
            users: shown,
        })
    }

    async fn user_plex_unlink(&self, ext: &Extensions, username: String) -> RpcResult<()> {
        let by = self.admin(ext).await?;
        let by = self.account(by).await?.username;
        let user = self.record(&username).await?;
        self.accounts()?
            .unlink(user.id, &by)
            .await
            .map_err(IntoRpc::into_rpc)?;
        Ok(())
    }

    async fn plex_account_servers(&self, ext: &Extensions) -> RpcResult<Vec<PlexAccountServer>> {
        let user = self.admin(ext).await?;
        let Some(resources) = self.offered_servers(user.user).await? else {
            return Err(error(
                error_code::NOT_CONFIGURED,
                "link your Plex account in My profile, or sign in with Plex, to list its servers",
            ));
        };
        let configured: Vec<(String, String)> = self
            .plex
            .composite()
            .map(|c| {
                c.servers()
                    .iter()
                    .map(|s| (s.id.clone(), s.catalog.base_url().to_owned()))
                    .collect()
            })
            .unwrap_or_default();
        Ok(crate::plex_accounts::account_servers(
            &resources,
            &configured,
        ))
    }

    async fn plex_account_token_use(&self, ext: &Extensions, url: String) -> RpcResult<()> {
        // It replaces `plex.token` (finding 44).
        let (settings, by) = self.settings_as_recent_admin(ext, true).await?;
        let user = self.admin(ext).await?;
        let Some(resources) = self.offered_servers(user.user).await? else {
            return Err(error(
                error_code::NOT_CONFIGURED,
                "sign in with Plex first: no Plex account lists this server",
            ));
        };
        let Some(token) = crate::plex_accounts::token_for_url(&resources, url.trim()) else {
            return Err(error(
                error_code::INVALID_INPUT,
                format!("the Plex account does not reach {}", url.trim()),
            ));
        };
        let kept = {
            let by = by.clone();
            settings
                .off_task(move |s| async move {
                    s.set(PLEX_TOKEN, &serde_json::Value::String(token), &by)
                        .await
                })
                .await
        };
        kept?;
        tracing::info!(
            by,
            url = url.trim(),
            "the Plex account's token for the server chosen is kept as plex.token"
        );
        Ok(())
    }

    async fn settings(&self, ext: &Extensions) -> RpcResult<Settings> {
        let (settings, _) = self.settings_as_admin(ext).await?;
        Ok(settings.settings().await)
    }

    async fn admin_actions(&self, ext: &Extensions) -> RpcResult<Vec<AdminAction>> {
        let (settings, _) = self.settings_as_admin(ext).await?;
        let waiting = settings
            .settings()
            .await
            .entries
            .iter()
            .filter(|e| e.restart_pending)
            .count();
        Ok(admin_actions(waiting))
    }

    async fn catalog_search(
        &self,
        ext: &Extensions,
        text: String,
        limit: u32,
    ) -> RpcResult<Vec<CatalogHit>> {
        self.admin(ext).await?;
        self.catalog_search_of(text, limit).await
    }

    async fn settings_index(&self, ext: &Extensions) -> RpcResult<Vec<SettingIndexEntry>> {
        self.settings_as_admin(ext).await?;
        Ok(crate::config::settings::SETTINGS
            .iter()
            .map(setting_index_entry)
            .collect())
    }

    async fn settings_schema(&self, ext: &Extensions) -> RpcResult<SettingsSchema> {
        self.settings_as_admin(ext).await?;
        Ok(settings_schema())
    }

    async fn setting_set(
        &self,
        ext: &Extensions,
        key: String,
        value: serde_json::Value,
    ) -> RpcResult<SettingEntry> {
        let (settings, by) = self
            .settings_as_recent_admin(ext, sensitive_setting(&key))
            .await?;
        Ok(settings
            .off_task(move |s| async move { s.set(&key, &value, &by).await })
            .await?)
    }

    async fn setting_unset(&self, ext: &Extensions, key: String) -> RpcResult<SettingEntry> {
        let (settings, by) = self
            .settings_as_recent_admin(ext, sensitive_setting(&key))
            .await?;
        Ok(settings
            .off_task(move |s| async move { s.unset(&key, &by).await })
            .await?)
    }

    async fn restart(&self, ext: &Extensions) -> RpcResult<()> {
        // Every device connected drops, and a server started by hand runs
        // whatever binary is at its path now.
        let (settings, by) = self.settings_as_recent_admin(ext, true).await?;
        settings.restart(&by);
        Ok(())
    }

    async fn config_reload(&self, ext: &Extensions) -> RpcResult<ConfigReload> {
        let (settings, by) = self.settings_as_recent_admin(ext, true).await?;
        // A change from outside, as any other (off_task): a client that
        // leaves does not cut the reload off between the files read and
        // the live settings brought to them.
        let reloaded = settings
            .off_task(move |s| async move { s.reload(&format!("configReload by {by}")).await })
            .await
            .map_err(|e| error(error_code::INVALID_INPUT, e.to_string()))?;
        Ok(ConfigReload {
            applied: reloaded.applied,
            after_restart: reloaded.after_restart,
        })
    }

    async fn uplink_measure(&self, ext: &Extensions) -> RpcResult<UplinkMeasurement> {
        self.admin(ext).await?;
        let client = reqwest::Client::builder()
            .user_agent(concat!("spoolframe-server/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| error(error_code::UNAVAILABLE, e.to_string()))?;
        let rates = crate::uplink::measure_upload(
            &client,
            crate::uplink::SPEED_TEST_UP,
            crate::uplink::MEASURE_BYTES,
            crate::uplink::MEASURE_UPLOADS,
        )
        .await
        .map_err(|e| error(error_code::UNAVAILABLE, e))?;
        let (upload_mbps, suggested_budget_mbps) = crate::uplink::summarize(&rates);
        tracing::info!(
            upload_mbps,
            suggested_budget_mbps,
            "the home's upload measured"
        );
        Ok(UplinkMeasurement {
            upload_mbps,
            samples_mbps: rates.iter().map(|r| r / 1_000_000.0).collect(),
            suggested_budget_mbps,
        })
    }

    async fn setup_state(&self, ext: &Extensions) -> RpcResult<SetupState> {
        let (settings, _) = self.settings_as_admin(ext).await?;
        Ok(setup_state(settings.setup()))
    }

    async fn setup_step_done(&self, ext: &Extensions, step: String) -> RpcResult<SetupState> {
        let (settings, by) = self.settings_as_admin(ext).await?;
        Ok(setup_state(
            settings
                .off_task(move |s| async move { s.setup_progress(Some(&step), false, &by).await })
                .await?,
        ))
    }

    async fn setup_finish(&self, ext: &Extensions) -> RpcResult<SetupState> {
        let (settings, by) = self.settings_as_admin(ext).await?;
        // A first admin made with a passkey adds a password before setup
        // ends: passkeys can all be lost, and then only a shell gets in.
        if !self
            .auth
            .store()
            .an_admin_has_a_password()
            .await
            .map_err(IntoRpc::into_rpc)?
        {
            return Err(error(
                error_code::INVALID_INPUT,
                "give the admin account a password before finishing: at least one admin needs one",
            ));
        }
        Ok(setup_state(
            settings
                .off_task(move |s| async move { s.setup_progress(None, true, &by).await })
                .await?,
        ))
    }

    async fn plex_discover(&self, ext: &Extensions) -> RpcResult<Vec<DiscoveredPlex>> {
        self.admin(ext).await?;
        // The setting now (it is live), else the default.
        let port = self
            .settings
            .as_ref()
            .map_or(spoolframe_plex::gdm::PORT, |s| s.plex_discovery_port());
        let found =
            spoolframe_plex::gdm::discover(&self.wizard.gdm, port, spoolframe_plex::gdm::WAIT)
                .await
                .map_err(|e| {
                    error(
                        error_code::UNAVAILABLE,
                        format!("cannot search the LAN: {e}"),
                    )
                })?;
        Ok(found
            .into_iter()
            .map(|f| DiscoveredPlex {
                name: f.name,
                url: f.url,
                version: f.version,
                machine_id: f.machine_id,
            })
            .collect())
    }

    async fn wan_try_mapping(&self, ext: &Extensions) -> RpcResult<MappingStatus> {
        self.admin(ext).await?;
        let port = self
            .status
            .told
            .get()
            .and_then(crate::announce::Told::own_port)
            .and_then(std::num::NonZeroU16::new)
            .ok_or_else(|| error(error_code::NOT_CONFIGURED, "the endpoint is starting"))?;
        let mapping = crate::wan::try_mapping(&*self.wizard.wan.mapper, port).await;
        Ok(mapping_status(Some(&(port.get(), mapping))))
    }

    async fn wan_lookup(&self, ext: &Extensions) -> RpcResult<String> {
        self.admin(ext).await?;
        self.wizard
            .wan
            .lookup
            .once(crate::wan::LookupVia::Wtfismyip)
            .await
            .map(|ip| ip.to_string())
            .map_err(|e| error(error_code::UNAVAILABLE, e))
    }

    async fn invite_create(&self, ext: &Extensions, invite: NewInvite) -> RpcResult<InviteCreated> {
        let caller = self.recent_admin(ext).await?;
        let Some(server) = self.status.invite().await else {
            return Err(error(
                error_code::NOT_CONFIGURED,
                "the server's endpoint is starting; try again in a moment",
            ));
        };
        let (created_by, origin) = self.maker(ext, caller).await?;
        let request = crate::invites::InviteRequest {
            kind: invite.kind.into(),
            note: invite.note.as_deref(),
            uses: invite.uses,
            expires_secs: invite.expires,
            role: invite.role,
        };
        let created = crate::invites::create(
            self.auth.store(),
            request,
            &created_by,
            &origin,
            self.federation.is_some(),
        )
        .await
        .map_err(|e| match e {
            crate::invites::CreateError::Invalid(message) => {
                error(error_code::INVALID_INPUT, message)
            }
            crate::invites::CreateError::Invite(e) => e.into_rpc(),
        })?;
        let invite = created.invite(server);
        Ok(InviteCreated {
            code: created.code.shown(),
            link: invite.link(),
            share_link: invite.share_link(),
            invite: invite_entry(created.record),
        })
    }

    async fn invite_list(&self, ext: &Extensions) -> RpcResult<Vec<InviteEntry>> {
        self.admin(ext).await?;
        let invites = self.auth.store().live_invites().await.map_err(internal)?;
        Ok(invites.into_iter().map(invite_entry).collect())
    }

    async fn invite_revoke(&self, ext: &Extensions, id: String) -> RpcResult<()> {
        self.recent_admin(ext).await?;
        self.auth
            .store()
            .revoke_invite(&spoolframe_protocol::InviteId::from(id.as_str()))
            .await
            .map_err(IntoRpc::into_rpc)?;
        tracing::info!(%id, "invite revoked");
        Ok(())
    }

    async fn all_connected_apps(&self, ext: &Extensions) -> RpcResult<Vec<ConnectedApp>> {
        self.admin(ext).await?;
        let grants = self
            .auth
            .store()
            .oauth_grants(None)
            .await
            .map_err(internal)?;
        Ok(grants.into_iter().map(connected_app).collect())
    }

    async fn revoke_any_connected_app(&self, ext: &Extensions, id: String) -> RpcResult<()> {
        let admin = self.admin(ext).await?;
        let grant = self
            .auth
            .store()
            .oauth_grant(&id.as_str().into())
            .await
            .map_err(internal)?
            .ok_or_else(no_such_app)?;
        self.revoke_app(&admin, grant).await
    }

    async fn audit_list(&self, ext: &Extensions, offset: u32, limit: u32) -> RpcResult<AuditPage> {
        self.admin(ext).await?;
        let (events, total) = self
            .auth
            .store()
            .audit_page(offset, limit.clamp(1, AUDIT_PAGE))
            .await
            .map_err(internal)?;
        Ok(AuditPage {
            events: events
                .into_iter()
                .map(|e| AuditEvent {
                    id: e.id,
                    at: e.at,
                    actor: e.actor_name.unwrap_or(e.actor),
                    client: e.client,
                    action: e.action,
                    target: e.target,
                    outcome: e.outcome,
                })
                .collect(),
            total,
        })
    }

    async fn grant_list(&self, ext: &Extensions) -> RpcResult<Vec<PortableGrant>> {
        self.admin(ext).await?;
        let grants = self.auth.store().grants().await.map_err(internal)?;
        Ok(grants
            .into_iter()
            .map(|g| PortableGrant {
                id: g.portable.to_string(),
                fingerprint: g.portable.fingerprint(),
                display_name: g.display_name,
                granted_at: g.granted_at,
                invite_id: g.invite_id.map(spoolframe_protocol::InviteId::into_string),
                live_sessions: g.live_sessions,
            })
            .collect())
    }

    async fn grant_revoke(&self, ext: &Extensions, id: String) -> RpcResult<()> {
        self.recent_admin(ext).await?;
        let no_such = || error(error_code::NO_SUCH_GRANT, format!("no grant to {id:?}"));
        let portable: spoolframe_protocol::PortableUserId = id.parse().map_err(|_| no_such())?;
        if !self
            .auth
            .store()
            .revoke_grant(portable)
            .await
            .map_err(internal)?
        {
            return Err(no_such());
        }
        tracing::info!(portable = %portable.fingerprint(), "portable grant revoked");
        Ok(())
    }

    async fn invite_link(&self, ext: &Extensions) -> RpcResult<ServerLink> {
        self.admin(ext).await?;
        match self.status.invite().await {
            Some(invite) => Ok(ServerLink {
                link: invite.link(),
                share_link: invite.share_link(),
            }),
            None => Err(error(
                error_code::NOT_CONFIGURED,
                "the server's endpoint is starting; try again in a moment",
            )),
        }
    }

    async fn plex_probe(
        &self,
        ext: &Extensions,
        url: String,
        token: Option<String>,
    ) -> RpcResult<PlexStatus> {
        let (settings, _) = self.settings_as_admin(ext).await?;
        let plex = PlexConfig {
            name: None,
            servers: Vec::new(),
            url,
            token_file: None,
            path_mapping: Vec::new(),
            watch_sync: None,
        };
        let url = plex
            .url()
            .map_err(|e| error(error_code::INVALID_INPUT, e.to_string()))?;
        // As `plexServerAdd` will add it: a pasted token, else the one the
        // caller's linked Plex account has for it (P3-12); a server already
        // added, with its own. Never another server's (PX-09 B-2): the URL
        // may be anyone's that answered discovery.
        let token = match token.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()) {
            Some(token) => Some(token),
            None => match self.linked_token_for(ext, url.as_str()).await? {
                Some(token) => Some(token),
                None => settings.server_token_at(url.as_str()).await,
            },
        };
        let catalog = PlexCatalog::new(url, token).map_err(internal)?;
        let mut status = libraries::plex_status(&catalog).await;
        // A server already added: its sections say which are libraries.
        if let Some(source) = self.plex.composite().and_then(|c| {
            c.servers()
                .iter()
                .find(|s| s.catalog.base_url() == catalog.base_url())
                .cloned()
        }) {
            settings.mark_served(&source.id, &mut status);
        }
        Ok(status)
    }

    async fn plex_pin_begin(&self, ext: &Extensions) -> RpcResult<PlexPin> {
        let (settings, _) = self.settings_as_admin(ext).await?;
        let pin = self
            .plex_tv(settings)
            .await?
            .begin(plex_forward(ext).as_deref())
            .await
            .map_err(|e| error(error_code::UNAVAILABLE, e.to_string()))?;
        self.pins.lock().insert(pin.id);
        Ok(PlexPin {
            id: pin.id,
            auth_url: pin.auth_url,
            expires_in: pin.expires_in,
        })
    }

    async fn plex_pin_check(
        &self,
        ext: &Extensions,
        id: u64,
        keep_token: bool,
    ) -> RpcResult<PlexPinState> {
        // Keeping the token replaces `plex.token` (finding 44); checked
        // before the PIN is, so an approved one waits for "Confirm it's
        // you" and is not used up.
        let (settings, by) = self.settings_as_recent_admin(ext, keep_token).await?;
        let caller = self.admin(ext).await?.user;
        if !self.pins.lock().contains(&id) {
            return Err(error(
                error_code::INVALID_INPUT,
                "not a PIN this server began",
            ));
        }
        let plex_tv = self.plex_tv(settings).await?;
        let state = plex_tv
            .check(id)
            .await
            .map_err(|e| error(error_code::UNAVAILABLE, e.to_string()))?;
        let token = match state {
            PinState::Waiting => return Ok(PlexPinState::Waiting),
            PinState::Expired => {
                self.pins.lock().remove(&id);
                return Ok(PlexPinState::Expired);
            }
            PinState::Linked(token) => token,
        };
        self.pins.lock().remove(&id);
        // Signing in to add another server leaves the first one's token
        // alone: each server added takes its own from the account.
        if keep_token {
            let (token, by) = (token.clone(), by.clone());
            settings
                .off_task(move |s| async move {
                    s.set(PLEX_TOKEN, &serde_json::Value::String(token), &by)
                        .await
                })
                .await?;
        }
        *self.signed_in.lock() = Some(SignedIn {
            token: token.clone(),
            user: caller,
            at: self.auth.store().now(),
        });
        // Only for the page to say who; the token is kept either way.
        let account = plex_tv.account(&token).await.unwrap_or_else(|e| {
            tracing::warn!(error = %e, "cannot ask plex.tv whose token it is");
            None
        });
        if keep_token {
            tracing::info!(
                by,
                account,
                "signed in with Plex: the token is kept as plex.token"
            );
        } else {
            tracing::info!(
                by,
                account,
                "signed in with Plex: its servers can be added with their own tokens"
            );
        }
        Ok(PlexPinState::Linked { account })
    }

    async fn plex_path_try(
        &self,
        ext: &Extensions,
        mappings: Vec<PathMappingEntry>,
        server: Option<String>,
        sections: Option<Vec<String>>,
    ) -> RpcResult<Vec<LibraryPathCheck>> {
        self.admin(ext).await?;
        let server = server.unwrap_or_else(|| FIRST_PLEX_SERVER.to_owned());
        let composite = self.plex.composite().ok_or_else(|| {
            error(
                error_code::NOT_CONFIGURED,
                "this server is not set up: no Plex server is configured",
            )
        })?;
        let source = composite.server(&server).ok_or_else(|| {
            error(
                error_code::INVALID_INPUT,
                format!("there is no Plex server {server}"),
            )
        })?;
        // Checked as the setting will be.
        let paths = crate::config::path_map(&libraries::mappings(mappings), "plex.path_mapping")
            .map_err(|e| error(error_code::INVALID_INPUT, e.to_string()))?;
        let plex = match sections {
            Some(sections) => source
                .catalog
                .unrestricted()
                .serving(Some(sections.into_iter().collect()))
                .trying_paths(paths),
            None => source.catalog.trying_paths(paths),
        };
        let reports = plex
            .check_paths(None, Scope::Sample(PATH_SAMPLE))
            .await
            .map_err(|e| error(error_code::UNAVAILABLE, e.to_string()))?;
        libraries::path_checks(reports, self.path_bases())
            .await
            .map_err(|e| error(error_code::UNAVAILABLE, e.to_string()))
    }

    async fn libraries(&self, ext: &Extensions) -> RpcResult<LibrariesOverview> {
        let (settings, _) = self.settings_as_admin(ext).await?;
        let mut overview = settings.libraries_overview(self.path_bases()).await?;
        self.with_sharing(&mut overview).await?;
        Ok(overview)
    }

    async fn library_add(
        &self,
        ext: &Extensions,
        server: String,
        section: String,
        name: Option<String>,
        sharing: Option<SourceSharingChange>,
    ) -> RpcResult<String> {
        // Shared with fewer than everyone narrows who sees it: a sharing
        // change, which asks for a recent sign-in (P9-12).
        let narrowed = sharing.as_ref().is_some_and(|s| !s.everyone);
        let (settings, by) = self.settings_as_recent_admin(ext, narrowed).await?;
        let change = match sharing {
            Some(change) => change,
            // Left out: everyone, and every paired server (owner's rule).
            None => SourceSharingChange {
                everyone: true,
                people: Vec::new(),
                pairs: self.live_pairs().await?,
            },
        };
        // Sharing written, the add, its undo and the pairs granted, all
        // in a task of their own: a client that leaves while Plex is asked
        // does not leave the source added without its pairs, or its
        // sharing not put back after a failed add.
        let (this, settings) = (self.clone(), settings.clone());
        crate::runtime::to_the_end(async move {
            this.add_shared(&settings, &server, &section, name.as_deref(), change, &by)
                .await
        })
        .await
    }

    async fn source_sharing_set(
        &self,
        ext: &Extensions,
        source: String,
        change: SourceSharingChange,
    ) -> RpcResult<SourceSharing> {
        let user = self.recent_admin(ext).await?;
        let by = self.account(user).await?.username;
        // The pairs and the sharing row written together, in a task of
        // their own: a client that leaves does not part them. Not while
        // a source is added or removed.
        let this = self.clone();
        crate::runtime::to_the_end(async move {
            let _sources = this.changing_sources().await;
            // Libraries not chosen yet are chosen first, so each is a
            // source.
            if let Some(settings) = &this.settings
                && settings.libraries_choose(&by).await?
            {
                this.wait_for_source(&source).await;
            }
            this.set_source_sharing(&source, change, &by).await
        })
        .await
    }

    async fn user_plex_sync_set_direction(
        &self,
        ext: &Extensions,
        username: String,
        server: String,
        direction: SyncDirection,
    ) -> RpcResult<()> {
        self.admin(ext).await?;
        let user = self.record(&username).await?;
        self.set_direction(
            crate::principal::Principal::LocalUser(user.id),
            &server,
            direction,
        )
        .await
    }

    async fn show_type(&self, ext: &Extensions, show: String) -> RpcResult<ShowType> {
        self.admin(ext).await?;
        let show = show_id(&show)?;
        self.auth.store().show_type(&show).await.map_err(internal)
    }

    async fn show_type_set(
        &self,
        ext: &Extensions,
        show: String,
        show_type: ShowType,
    ) -> RpcResult<()> {
        let user = self.admin(ext).await?;
        let show = show_id(&show)?;
        if show_type == ShowType::Unknown {
            return Err(error(error_code::INVALID_INPUT, "unknown show type"));
        }
        let actor = user.user;
        let by = self.account(user).await?.username;
        self.auth
            .store()
            .set_show_type(&show, show_type, &by)
            .await
            .map_err(internal)?;
        // Who listed which show how (review of PR #80): everyone's apps
        // change with it.
        let target = format!("{show} {}", show_type.as_str());
        self.audit_web(actor, "show.type", &target).await;
        Ok(())
    }

    async fn library_rename(&self, ext: &Extensions, id: String, name: String) -> RpcResult<()> {
        let (settings, by) = self.settings_as_admin(ext).await?;
        Ok(settings
            .off_task(move |s| async move { s.library_rename(&id, &name, &by).await })
            .await?)
    }

    async fn library_move(&self, ext: &Extensions, id: String, position: u32) -> RpcResult<()> {
        let (settings, by) = self.settings_as_admin(ext).await?;
        let position = usize::try_from(position).unwrap_or(usize::MAX);
        Ok(settings
            .off_task(move |s| async move { s.library_move(&id, position, &by).await })
            .await?)
    }

    async fn library_set_sync(
        &self,
        ext: &Extensions,
        id: String,
        sync: SyncDirection,
    ) -> RpcResult<()> {
        let (settings, by) = self.settings_as_admin(ext).await?;
        Ok(settings
            .off_task(move |s| async move { s.library_set_sync(&id, sync, &by).await })
            .await?)
    }

    async fn library_remove(&self, ext: &Extensions, id: String) -> RpcResult<()> {
        let (settings, by) = self.settings_as_recent_admin(ext, true).await?;
        // Its pairs' grants revoked, then it is removed, in a task of
        // their own: a client that leaves does not part them, and a
        // removal that fails after the grants went can be asked again.
        let (this, settings) = (self.clone(), settings.clone());
        crate::runtime::to_the_end(async move {
            let _sources = settings.changing_sources().await;
            this.drop_grants(|library| library.to_string() == id, &by)
                .await?;
            Ok(settings.library_remove(&id, &by).await?)
        })
        .await
    }

    async fn plex_server_add(
        &self,
        ext: &Extensions,
        url: String,
        token: Option<String>,
    ) -> RpcResult<PlexServerEntry> {
        // The first server takes the token kept before it, so its address
        // is where that token goes (finding 47), as `plex.url` is. A later
        // one has its own token, given or the linked account's for it.
        let (settings, _) = self.settings_as_admin(ext).await?;
        let first = !settings.plex_configured()?;
        let (settings, by) = self.settings_as_recent_admin(ext, first).await?;
        let token = match token.filter(|t| !t.trim().is_empty()) {
            Some(token) => Some(token),
            None => self.linked_token_for(ext, &url).await?,
        };
        let id = settings
            .off_task({
                let (url, by) = (url.clone(), by.clone());
                move |s| async move { s.plex_server_add(&url, token.as_deref(), &by).await }
            })
            .await?;
        let overview = settings.libraries_overview(self.path_bases()).await?;
        overview
            .servers
            .into_iter()
            .find(|s| s.id == id)
            .ok_or_else(|| internal("the server added is not configured"))
    }

    async fn plex_server_set_token(
        &self,
        ext: &Extensions,
        id: String,
        token: String,
    ) -> RpcResult<()> {
        let (settings, by) = self.settings_as_recent_admin(ext, true).await?;
        Ok(settings
            .off_task(move |s| async move { s.plex_server_set_token(&id, &token, &by).await })
            .await?)
    }

    async fn plex_server_token_from_account(&self, ext: &Extensions, id: String) -> RpcResult<()> {
        let (settings, by) = self.settings_as_recent_admin(ext, true).await?;
        let user = self.admin(ext).await?;
        let Some(url) = self.plex.composite().and_then(|c| {
            c.servers()
                .iter()
                .find(|s| s.id == id)
                .map(|s| s.catalog.base_url().to_owned())
        }) else {
            return Err(error(
                error_code::INVALID_INPUT,
                format!("there is no Plex server {id}"),
            ));
        };
        // The account just signed in with first: that is what the token
        // row's Sign in with Plex asked for, even with another linked.
        // Taken: one sign-in keeps one token.
        let account = match self.take_sign_in(user.user) {
            Some(token) => Some(token),
            None => self.account_token(user.user).await?,
        };
        let Some(account) = account else {
            return Err(error(
                error_code::NOT_CONFIGURED,
                "sign in with Plex first: no Plex account lists this server",
            ));
        };
        let resources = self.servers_of(&account).await?;
        let Some(token) = crate::plex_accounts::token_for_url(&resources, &url) else {
            return Err(error(
                error_code::INVALID_INPUT,
                format!("the Plex account does not reach {url}"),
            ));
        };
        let set = {
            let (id, by) = (id.clone(), by.clone());
            settings
                .off_task(move |s| async move {
                    s.plex_server_set_token_at(&id, &url, &token, &by).await
                })
                .await
        };
        set?;
        // Never the token itself.
        tracing::info!(
            by,
            server = id,
            "signed in with Plex: the account's token for this server is kept"
        );
        Ok(())
    }

    async fn plex_server_set_paths(
        &self,
        ext: &Extensions,
        id: String,
        mappings: Vec<PathMappingEntry>,
    ) -> RpcResult<()> {
        let (settings, by) = self.settings_as_admin(ext).await?;
        let mappings = libraries::mappings(mappings);
        Ok(settings
            .off_task(move |s| async move { s.plex_server_set_paths(&id, mappings, &by).await })
            .await?)
    }

    async fn plex_server_remove(&self, ext: &Extensions, id: String) -> RpcResult<()> {
        // A recent sign-in (P9-12): removing a server removes its
        // sources, which the owner asks one for, though it sends no token
        // anywhere new (finding 47).
        let (settings, by) = self.settings_as_recent_admin(ext, true).await?;
        let (this, settings) = (self.clone(), settings.clone());
        crate::runtime::to_the_end(async move {
            let _sources = settings.changing_sources().await;
            // Its sources' grants go first, as a removed source's do.
            this.drop_grants(
                |library| {
                    library.namespace() == spoolframe_types::Namespace::Plex
                        && crate::catalog::ids::library_local(library).0 == id
                },
                &by,
            )
            .await?;
            Ok(settings.plex_server_remove(&id, &by).await?)
        })
        .await
    }

    async fn catalog_library(&self, ext: &Extensions, id: String) -> RpcResult<CatalogLibrary> {
        self.admin(ext).await?;
        self.catalog_library_of(id).await
    }

    async fn catalog_rows(&self, ext: &Extensions, query: CatalogQuery) -> RpcResult<CatalogPage> {
        let user = self.admin(ext).await?;
        self.catalog_rows_of(user.user, query).await
    }

    async fn catalog_filter_values(
        &self,
        ext: &Extensions,
        id: String,
    ) -> RpcResult<spoolframe_admin_api::ItemFilterValues> {
        self.admin(ext).await?;
        self.catalog_filter_values_of(id).await
    }

    async fn catalog_paired_libraries(
        &self,
        ext: &Extensions,
    ) -> RpcResult<Vec<spoolframe_admin_api::PairedServer>> {
        self.admin(ext).await?;
        self.catalog_paired_libraries_of().await
    }

    async fn catalog_paired_items(
        &self,
        ext: &Extensions,
        query: spoolframe_admin_api::PairedQuery,
    ) -> RpcResult<spoolframe_admin_api::PairedPage> {
        let user = self.admin(ext).await?;
        self.catalog_paired_items_of(user.user, query).await
    }

    async fn catalog_paired_item(
        &self,
        ext: &Extensions,
        id: String,
    ) -> RpcResult<spoolframe_admin_api::PairedItem> {
        let user = self.admin(ext).await?;
        self.catalog_paired_item_of(user.user, id).await
    }

    async fn catalog_children(
        &self,
        ext: &Extensions,
        library: String,
        id: String,
    ) -> RpcResult<Vec<CatalogRow>> {
        self.admin(ext).await?;
        self.catalog_children_of(library, id).await
    }

    async fn catalog_item(&self, ext: &Extensions, id: String) -> RpcResult<CatalogItem> {
        let user = self.admin(ext).await?;
        self.catalog_item_of(user.user, id).await
    }

    async fn catalog_artwork(&self, ext: &Extensions, id: String) -> RpcResult<Vec<ArtworkInfo>> {
        self.admin(ext).await?;
        self.catalog_artwork_of(id).await
    }

    async fn catalog_check_paths(&self, ext: &Extensions, id: String) -> RpcResult<PathsChecked> {
        self.admin(ext).await?;
        self.catalog_check_paths_of(id).await
    }

    async fn activity(&self, ext: &Extensions) -> RpcResult<Activity> {
        self.admin(ext).await?;
        let Some(metrics) = &self.metrics else {
            return Err(error(
                error_code::NOT_CONFIGURED,
                "this server keeps no metrics",
            ));
        };
        let (history, now) = metrics.activity().await;
        let federation = metrics.federation_on().then(|| now.federation.clone());
        let names: std::collections::HashMap<_, _> = self
            .auth
            .store()
            .list_users()
            .await
            .map_err(IntoRpc::into_rpc)?
            .into_iter()
            .map(|u| (u.id, u.username))
            .collect();
        Ok(Activity {
            sample_secs: crate::metrics::history::SAMPLE_EVERY.as_secs() as u32,
            now: metrics.now_point(&now),
            history,
            totals: now.totals,
            plex: metrics
                .plex_servers()
                .into_iter()
                .map(|(id, name, counts)| PlexServerActivity {
                    id,
                    name,
                    requests: counts.requests,
                    errors: counts.errors,
                    mean_latency_ms: (counts.requests > 0)
                        .then(|| counts.sum_seconds * 1000.0 / counts.requests as f64),
                })
                .collect(),
            sessions: metrics
                .sessions()
                .into_iter()
                .map(|s| UserSessionCount {
                    user_id: format!("local:{}", s.user),
                    username: names.get(&s.user).cloned().unwrap_or_default(),
                    app: s.app,
                    web: s.web,
                })
                .collect(),
            federation,
        })
    }

    async fn telemetry_status(&self, ext: &Extensions) -> RpcResult<TelemetryStatus> {
        self.admin(ext).await?;
        let now = crate::metrics::history::unix_ms();
        let metrics = MetricsEndpointStatus {
            enabled: self.metrics.as_ref().is_some_and(|m| m.access().enabled()),
            path: "/metrics".into(),
            refused: self
                .metrics
                .as_ref()
                .map(|m| m.access().refused_last_hour(now))
                .unwrap_or_default()
                .into_iter()
                .map(|r| RefusedScrape {
                    address: r.address.to_string(),
                    count: r.count,
                    last_at: r.last_at,
                })
                .collect(),
        };
        let Some(telemetry) = &self.telemetry else {
            return Ok(TelemetryStatus {
                otlp: None,
                resource: Vec::new(),
                metrics,
            });
        };
        let otlp = telemetry.status().map(|(settings, status)| OtlpStatus {
            // The monitoring page's view: never the credentials an
            // endpoint may carry (`https://user:token@host`).
            endpoint: settings.endpoint_redacted().into_owned(),
            protocol: match settings.protocol {
                crate::telemetry::Protocol::Grpc => "grpc".into(),
                crate::telemetry::Protocol::Http => "http".into(),
            },
            traces: settings.traces,
            metrics: settings.metrics,
            logs: settings.logs,
            header_names: settings.headers.into_iter().map(|(k, _)| k).collect(),
            last_export_at: status.last_export_at,
            dropped: status.dropped,
            dropping_since: status.dropping_since,
            last_error: status.last_error,
            last_error_at: status.last_error_at,
            metrics_every_secs: telemetry.metrics_every().as_secs() as u32,
        });
        Ok(TelemetryStatus {
            otlp,
            resource: telemetry
                .resource_attributes()
                .into_iter()
                .map(|(key, value)| ResourceAttribute { key, value })
                .collect(),
            metrics,
        })
    }

    async fn logs(&self, ext: &Extensions, query: LogQuery) -> RpcResult<LogPage> {
        self.admin(ext).await?;
        self.log_page(&query)
    }

    async fn playbacks(&self, ext: &Extensions) -> RpcResult<spoolframe_admin_api::PlaybackList> {
        self.admin(ext).await?;
        self.playback_list()
    }

    async fn playback(
        &self,
        ext: &Extensions,
        id: String,
    ) -> RpcResult<spoolframe_admin_api::PlaybackDetail> {
        self.admin(ext).await?;
        self.playback_debug()?
            .detail(&id)
            .await
            .ok_or_else(|| no_such_playback(&id))
    }

    async fn playback_stop(&self, ext: &Extensions, id: String) -> RpcResult<()> {
        self.admin(ext).await?;
        self.stop_playback(&id)
    }

    async fn playback_end_conversion(&self, ext: &Extensions, id: String) -> RpcResult<()> {
        self.admin(ext).await?;
        self.playback_debug()?
            .end_conversion(&id)
            .map_err(|e| match e {
                crate::playback::EndConversionError::NotFound => no_such_playback(&id),
                crate::playback::EndConversionError::NoConversion => error(
                    error_code::NO_CONVERSION,
                    "this playback plays the file as it is: there is no conversion to end",
                ),
            })
    }

    async fn catalog_debug(
        &self,
        ext: &Extensions,
        id: String,
    ) -> RpcResult<spoolframe_admin_api::ItemDebug> {
        self.admin(ext).await?;
        let id = catalog::media_id(&id)?;
        self.playback_debug()?.item(&id).await.map_err(debug_error)
    }

    async fn subtitle_timings(
        &self,
        ext: &Extensions,
        id: String,
    ) -> RpcResult<Vec<spoolframe_admin_api::SubtitleTimingInfo>> {
        let admin = self.admin(ext).await?;
        let id = catalog::media_id(&id)?;
        self.playback_debug()?
            .subtitle_timings(&id, &admin_actor(&admin))
            .await
            .map_err(debug_error)
    }

    async fn subtitle_sync(
        &self,
        ext: &Extensions,
        id: String,
        track: u32,
    ) -> RpcResult<spoolframe_admin_api::SubtitleTimingInfo> {
        self.admin(ext).await?;
        let id = catalog::media_id(&id)?;
        self.playback_debug()?
            .retime(&id, track, crate::playback_debug::Retime::Sync)
            .await
            .map_err(debug_error)
    }

    async fn subtitle_use_original(
        &self,
        ext: &Extensions,
        id: String,
        track: u32,
    ) -> RpcResult<spoolframe_admin_api::SubtitleTimingInfo> {
        self.admin(ext).await?;
        let id = catalog::media_id(&id)?;
        self.playback_debug()?
            .retime(&id, track, crate::playback_debug::Retime::UseOriginal)
            .await
            .map_err(debug_error)
    }

    async fn subtitle_set_offset(
        &self,
        ext: &Extensions,
        id: String,
        track: u32,
        offset_ms: i64,
    ) -> RpcResult<spoolframe_admin_api::SubtitleTimingInfo> {
        let admin = self.admin(ext).await?;
        let id = catalog::media_id(&id)?;
        // Recorded with the track: who set it, by the name users see.
        let name = self.shown_name(&admin).await;
        let change = crate::playback_debug::Retime::Offset {
            offset_ms,
            by: crate::principal::Principal::LocalUser(admin.user).to_string(),
            name,
        };
        self.playback_debug()?
            .retime(&id, track, change)
            .await
            .map_err(debug_error)
    }

    async fn subtitle_search(
        &self,
        ext: &Extensions,
        id: String,
        language: Option<String>,
    ) -> RpcResult<spoolframe_types::SubtitleSearch> {
        let admin = self.admin(ext).await?;
        let id = catalog::media_id(&id)?;
        self.playback_debug()?
            .subtitle_downloads
            .search(&id, language.as_deref(), &admin_actor(&admin))
            .await
            .map_err(download_error)
    }

    async fn subtitle_download(
        &self,
        ext: &Extensions,
        id: String,
        result: String,
    ) -> RpcResult<spoolframe_types::SubtitleDownloaded> {
        let admin = self.admin(ext).await?;
        let id = catalog::media_id(&id)?;
        let asker = crate::subtitle_downloads::Asker {
            actor: admin_actor(&admin),
            name: self.shown_name(&admin).await,
        };
        self.playback_debug()?
            .subtitle_downloads
            .download(&id, &result, &asker)
            .await
            .map_err(download_error)
    }

    async fn subtitle_remove(
        &self,
        ext: &Extensions,
        id: String,
        download: String,
    ) -> RpcResult<()> {
        let admin = self.admin(ext).await?;
        let id = catalog::media_id(&id)?;
        self.playback_debug()?
            .subtitle_downloads
            .remove(&id, &download.as_str().into(), &admin_actor(&admin))
            .await
            .map_err(download_error)
    }

    async fn user_subtitle_downloads(&self, ext: &Extensions, username: String) -> RpcResult<bool> {
        self.admin(ext).await?;
        let user = self.record(&username).await?;
        let principal = crate::principal::Principal::LocalUser(user.id).into();
        self.auth
            .store()
            .may_download_subtitles(&principal)
            .await
            .map_err(internal)
    }

    async fn user_set_subtitle_downloads(
        &self,
        ext: &Extensions,
        username: String,
        allowed: bool,
    ) -> RpcResult<()> {
        let admin = self.admin(ext).await?;
        let user = self.record(&username).await?;
        let principal = crate::principal::Principal::LocalUser(user.id).into();
        let by = crate::principal::Principal::LocalUser(admin.user);
        self.auth
            .store()
            .set_may_download_subtitles(&principal, allowed, &by)
            .await
            .map_err(internal)?;
        tracing::info!(%username, allowed, "subtitle downloads changed by an admin");
        Ok(())
    }

    async fn subtitle_usage(
        &self,
        ext: &Extensions,
    ) -> RpcResult<spoolframe_admin_api::SubtitleUsage> {
        use spoolframe_admin_api::{
            SubtitleAccountCount, SubtitleSiteUsage, SubtitleUsage, SubtitleUserUsage,
        };
        self.admin(ext).await?;
        let usage = self
            .playback_debug()?
            .subtitle_downloads
            .usage()
            .await
            .map_err(internal)?;
        // A local user by their username and the name they go by now; a
        // portable user by the name they downloaded under.
        let local: std::collections::HashMap<String, (String, String)> = self
            .auth
            .store()
            .list_users()
            .await
            .map_err(IntoRpc::into_rpc)?
            .into_iter()
            .map(|u| {
                let shown = u.display_name.clone().unwrap_or_else(|| u.username.clone());
                (
                    crate::principal::Principal::LocalUser(u.id).to_string(),
                    (u.username, shown),
                )
            })
            .collect();
        Ok(SubtitleUsage {
            sites: usage
                .sites
                .into_iter()
                .map(|s| SubtitleSiteUsage {
                    source: s.source.id().into(),
                    downloads: s.downloads,
                    account: s.account.map(|a| SubtitleAccountCount {
                        used: a.used,
                        remaining: a.remaining,
                        limit: a.used.map(|used| used.saturating_add(a.remaining)),
                        resets_at: a.resets_at,
                        at: a.at,
                    }),
                })
                .collect(),
            daily_limit_per_user: usage.daily_limit_per_user,
            users: usage
                .users
                .into_iter()
                .map(|u| {
                    let (username, name) = match local.get(&u.principal) {
                        Some((username, shown)) => (Some(username.clone()), shown.clone()),
                        None if u.name.is_empty() => (None, u.principal.clone()),
                        None => (None, u.name),
                    };
                    SubtitleUserUsage {
                        username,
                        name,
                        downloads: u.downloads,
                        remaining: u.remaining,
                    }
                })
                .collect(),
            daily_limit_per_peer: usage.daily_limit_per_peer,
            pairs: usage
                .pairs
                .into_iter()
                .map(|p| spoolframe_admin_api::SubtitlePairUsage {
                    // A pair that never said its name is named by its id.
                    name: if p.name.is_empty() {
                        p.server_id
                    } else {
                        p.name
                    },
                    downloads: p.downloads,
                    remaining: p.remaining,
                })
                .collect(),
        })
    }

    async fn catalog_plan_for(
        &self,
        ext: &Extensions,
        id: String,
        request: spoolframe_admin_api::PlanFor,
    ) -> RpcResult<spoolframe_admin_api::PlanView> {
        self.admin(ext).await?;
        let id = catalog::media_id(&id)?;
        self.playback_debug()?
            .plan_for(&id, &request)
            .await
            .map_err(debug_error)
    }

    async fn optimized_overview(
        &self,
        ext: &Extensions,
    ) -> RpcResult<spoolframe_admin_api::OptimizedOverview> {
        self.admin(ext).await?;
        self.optimized_view().await
    }

    async fn optimized_profile_put(
        &self,
        ext: &Extensions,
        profile: spoolframe_admin_api::OptimizedProfile,
    ) -> RpcResult<spoolframe_admin_api::OptimizedProfileWritten> {
        let admin = self.admin(ext).await?;
        self.put_optimized_profile(&admin, profile).await
    }

    async fn optimized_profile_delete(&self, ext: &Extensions, name: String) -> RpcResult<u64> {
        let admin = self.admin(ext).await?;
        self.delete_optimized_profile(&admin, &name).await
    }

    async fn optimized_outdated_delete(
        &self,
        ext: &Extensions,
        profile: Option<String>,
    ) -> RpcResult<spoolframe_admin_api::OptimizedDeleted> {
        let admin = self.admin(ext).await?;
        self.delete_outdated_copies(&admin, profile.as_deref())
            .await
    }

    async fn optimized_copy_delete(
        &self,
        ext: &Extensions,
        id: String,
    ) -> RpcResult<spoolframe_admin_api::OptimizedCopyDeleted> {
        let admin = self.admin(ext).await?;
        self.delete_optimized_copy(&admin, &id).await
    }

    async fn optimized_request_put(
        &self,
        ext: &Extensions,
        request: spoolframe_admin_api::OptimizedRequestPut,
    ) -> RpcResult<spoolframe_admin_api::OptimizedRequest> {
        let admin = self.admin(ext).await?;
        self.put_optimized_request(&admin, request).await
    }

    async fn optimized_requests(
        &self,
        ext: &Extensions,
    ) -> RpcResult<Vec<spoolframe_admin_api::OptimizedRequest>> {
        self.admin(ext).await?;
        self.optimized_request_views().await
    }

    async fn optimized_request_delete(&self, ext: &Extensions, id: String) -> RpcResult<bool> {
        let admin = self.admin(ext).await?;
        self.delete_optimized_request(&admin, &id).await
    }

    async fn optimized_request_pin(
        &self,
        ext: &Extensions,
        id: String,
        pinned: bool,
    ) -> RpcResult<spoolframe_admin_api::OptimizedRequest> {
        let admin = self.admin(ext).await?;
        self.pin_optimized_request(&admin, &id, pinned).await
    }

    async fn diagnostics_list(
        &self,
        ext: &Extensions,
    ) -> RpcResult<Vec<spoolframe_admin_api::DiagnosticsSummary>> {
        self.admin(ext).await?;
        self.diagnostics_rows().await
    }

    async fn diagnostics(
        &self,
        ext: &Extensions,
        id: String,
    ) -> RpcResult<spoolframe_admin_api::DiagnosticsDetail> {
        self.admin(ext).await?;
        self.diagnostics_detail(&id).await
    }

    async fn diagnostics_delete(&self, ext: &Extensions, id: String) -> RpcResult<()> {
        let admin = self.admin(ext).await?;
        self.diagnostics_remove(&id).await?;
        tracing::info!(%id, admin = %admin.user, "diagnostics report deleted");
        Ok(())
    }
}

/// An admin caller's rights, as the services that judge access take them.
fn admin_actor(admin: &ApiSessionUser) -> crate::principal::Actor {
    crate::principal::Actor {
        principal: crate::principal::Principal::LocalUser(admin.user),
        admin: true,
        federated: false,
    }
}

/// A subtitle search, download or removal refused (PX-02).
fn download_error(e: crate::subtitle_downloads::DownloadError) -> ErrorObjectOwned {
    use crate::subtitle_downloads::DownloadError;
    use crate::subtitle_site::SiteError;
    match e {
        DownloadError::NoSource => error(
            error_code::NOT_CONFIGURED,
            "no subtitle site is turned on: pick one in Settings › Subtitles (SubDL also \
             needs its API key)",
        ),
        DownloadError::NotFound(what) => {
            error(error_code::INVALID_INPUT, format!("{what} not found"))
        }
        DownloadError::NotAllowed(why) => error(error_code::NOT_ALLOWED, why),
        DownloadError::QuotaExhausted {
            whose,
            resets_at,
            site,
        } => ErrorObjectOwned::owned(
            error_code::QUOTA_EXHAUSTED,
            match (whose, site) {
                (spoolframe_types::QuotaOf::User, _) => {
                    "you have no subtitle downloads left today".to_owned()
                }
                (_, Some(site)) => {
                    format!("the server's {site} account has no downloads left today")
                }
                (_, None) => "the server's subtitle account has no downloads left today".to_owned(),
            },
            Some(serde_json::json!({
                "whose": whose,
                "resetsAt": resets_at,
                "site": site.map(|s| s.id()),
            })),
        ),
        DownloadError::InvalidInput(why) => error(error_code::INVALID_INPUT, why),
        DownloadError::Site {
            site: source,
            error: SiteError::RateLimited { retry_after_ms },
        } => ErrorObjectOwned::owned(
            error_code::RATE_LIMITED,
            format!("{source} asks to wait before the next request"),
            Some(serde_json::json!({ "retryAfterMs": retry_after_ms })),
        ),
        DownloadError::Site { site, error: e } => {
            // The site's own words in the log only (`SiteError::user_message`).
            tracing::warn!(%site, error = %e, "a subtitle search or download failed");
            error(error_code::UNAVAILABLE, e.user_message(site))
        }
        DownloadError::Catalog(e) => catalog::catalog_error(e),
        DownloadError::Unavailable(why) => error(error_code::UNAVAILABLE, why),
        DownloadError::Io(why) => {
            tracing::warn!(error = %why, "a downloaded subtitle could not be kept or removed");
            internal(why)
        }
        DownloadError::Store(e) => internal(e),
    }
}

/// The most entries one page of the audit list holds.
const AUDIT_PAGE: u32 = 200;

fn no_such_app() -> ErrorObjectOwned {
    error(error_code::NO_SUCH_APP, "no such connected app")
}

/// A grant as Connected apps shows it.
fn connected_app(g: crate::store::oauth::GrantRecord) -> ConnectedApp {
    ConnectedApp {
        return_host: crate::oauth::return_host(&g.redirect_uri),
        scopes: g.scopes.split_whitespace().map(str::to_owned).collect(),
        id: g.id.into_string(),
        client_name: g.client_name,
        connected_at: g.created_at,
        last_call_at: g.last_call_at,
        calls_today: g.calls_today,
        username: g.username,
    }
}

fn no_such_playback(id: &str) -> ErrorObjectOwned {
    error(
        error_code::NO_SUCH_PLAYBACK,
        format!("no playback {id} is open or ended in the last hour"),
    )
}

fn debug_error(e: crate::playback_debug::DebugError) -> ErrorObjectOwned {
    use crate::playback_debug::DebugError;
    match e {
        DebugError::Catalog(e) => catalog::catalog_error(e),
        DebugError::Unreadable(why) => error(error_code::UNAVAILABLE, why),
        DebugError::NoSuchDevice(why) => error(error_code::NO_SUCH_DEVICE, why),
        DebugError::Timing(e) => {
            use crate::subtitle_sync::TimingError;
            match e {
                TimingError::NoSuchTrack(_)
                | TimingError::NotExternalText
                | TimingError::OffsetTooLarge => error(error_code::INVALID_INPUT, e.to_string()),
                TimingError::Io(why) => error(error_code::UNAVAILABLE, why),
                TimingError::Store(e) => internal(e),
            }
        }
    }
}

/// The source revision this binary was built from, when the build named
/// one (P3-18): the nix package sets `SPOOLFRAME_GIT_REV` to the flake's
/// short revision; a plain `cargo build` leaves it out.
const BUILD_REVISION: Option<&str> = option_env!("SPOOLFRAME_GIT_REV");

fn revision(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|r| !r.is_empty())
        .map(str::to_owned)
}

/// How many files of each library the wizard's path check, and the
/// libraries overview, read: as many as the check at startup.
pub const PATH_SAMPLE: u32 = 5;

/// How long a Sign in with Plex's account token is kept, in seconds.
const SIGN_IN_KEPT: i64 = 10 * 60;

/// A Sign in with Plex's account token, the admin who signed in, and
/// when (store seconds).
#[derive(Clone)]
struct SignedIn {
    token: String,
    user: crate::store::users::LocalUserId,
    at: i64,
}

fn setup_state((done, finished): (Vec<String>, bool)) -> SetupState {
    SetupState { finished, done }
}

impl AdminApi {
    /// The name users see for admin `admin`: their display name, else
    /// their username.
    async fn shown_name(&self, admin: &ApiSessionUser) -> String {
        match self.auth.store().user_by_id(admin.user).await {
            Ok(Some(user)) => user.display_name.unwrap_or(user.username),
            _ => admin.user.to_string(),
        }
    }

    /// The token the caller's own linked Plex account has for the server
    /// at `url`, if it reaches it (P3-12): plex.tv hands out one per
    /// server. `None` without a link, or when plex.tv cannot be asked.
    async fn linked_token_for(&self, ext: &Extensions, url: &str) -> RpcResult<Option<String>> {
        let (_, user) = self.caller(ext).await?;
        let linked = match &self.accounts {
            Some(accounts) => accounts.account(user.user).await.map_err(internal)?,
            None => None,
        };
        let token = match linked {
            Some(link) => link.token,
            None => match self.wizard_sign_in(user.user) {
                Some(token) => token,
                None => return Ok(None),
            },
        };
        match self.servers_of(&token).await {
            Ok(resources) => Ok(crate::plex_accounts::token_for_url(&resources, url.trim())),
            Err(e) => {
                tracing::warn!(error = %e.message(), "cannot list the Plex account's servers");
                Ok(None)
            }
        }
    }

    /// The account token `user`'s last Sign in with Plex got, while it is
    /// kept; never another admin's.
    fn wizard_sign_in(&self, user: crate::store::users::LocalUserId) -> Option<String> {
        let now = self.auth.store().now();
        let mut kept = self.signed_in.lock();
        if kept
            .as_ref()
            .is_some_and(|s| now.saturating_sub(s.at) >= SIGN_IN_KEPT)
        {
            *kept = None;
        }
        kept.as_ref()
            .filter(|s| s.user == user)
            .map(|s| s.token.clone())
    }

    /// [`Self::wizard_sign_in`], let go once taken.
    fn take_sign_in(&self, user: crate::store::users::LocalUserId) -> Option<String> {
        let token = self.wizard_sign_in(user)?;
        *self.signed_in.lock() = None;
        Some(token)
    }

    /// The Plex servers `token`'s account reaches, asked of plex.tv.
    async fn servers_of(
        &self,
        token: &str,
    ) -> RpcResult<Vec<spoolframe_plex::account::PlexResource>> {
        if let Some(accounts) = &self.accounts {
            return accounts.servers(token).await.map_err(IntoRpc::into_rpc);
        }
        let Some(settings) = &self.settings else {
            return Err(error(
                error_code::NOT_CONFIGURED,
                "this server does not reach plex.tv",
            ));
        };
        self.plex_tv(settings)
            .await?
            .servers(token)
            .await
            .map_err(|e| error(error_code::UNAVAILABLE, e.to_string()))
    }

    /// The servers of the Plex account `user` is offered: their own linked
    /// one, else the one the wizard last signed in with (P3-10), before
    /// anyone has linked one. `None` without either.
    async fn offered_servers(
        &self,
        user: crate::store::users::LocalUserId,
    ) -> RpcResult<Option<Vec<spoolframe_plex::account::PlexResource>>> {
        let token = match self.account_token(user).await? {
            Some(token) => token,
            None => match self.wizard_sign_in(user) {
                Some(token) => token,
                None => return Ok(None),
            },
        };
        Ok(Some(self.servers_of(&token).await?))
    }

    /// Where suggested path mappings are looked for: `None` for the
    /// usual places, which [`libraries::path_checks`] lists off the async
    /// threads.
    fn path_bases(&self) -> Option<Vec<std::path::PathBuf>> {
        self.wizard.path_bases.clone()
    }

    async fn plex_tv(&self, settings: &RuntimeSettings) -> RpcResult<PlexTv> {
        let client_id = settings.plex_client_id().await.map_err(internal)?;
        PlexTv::new(
            self.wizard.plex_tv.clone(),
            self.wizard.plex_app.clone(),
            client_id,
        )
        .map_err(|e| error(error_code::UNAVAILABLE, e.to_string()))
    }

    /// Before the first admin exists: the setup code from the log is
    /// right, and with `insecure_cookies` the session cookie is sent
    /// without `Secure` from now on, so the admin made next stays signed
    /// in over plain HTTP (P3-10). The code is what authorizes it, as it
    /// authorizes making the admin.
    pub(crate) async fn setup_check(
        &self,
        ext: &Extensions,
        code: &str,
        insecure_cookies: bool,
    ) -> RpcResult<()> {
        self.setup_code(ext, code)?;
        if !self.setup_open().await? {
            return Err(UserError::AlreadySetUp.into_rpc());
        }
        if insecure_cookies {
            let Some(settings) = &self.settings else {
                return Err(error(
                    error_code::NOT_CONFIGURED,
                    "this server does not change settings at run time",
                ));
            };
            settings
                .off_task(|s| async move {
                    s.set(
                        "admin.insecure_cookies",
                        &serde_json::Value::Bool(true),
                        "the setup code",
                    )
                    .await
                })
                .await?;
        }
        Ok(())
    }
}

/// `adminActions`' list, with `waiting` restart settings changed: the
/// actions the admin API has, as the WebCommandPalette board offers them.
fn admin_actions(waiting: usize) -> Vec<AdminAction> {
    let action = |kind, label: &str, description: String| AdminAction {
        kind,
        label: label.to_owned(),
        description,
        confirm: false,
        recent_sign_in: false,
        needs_item: false,
    };
    let restart_line = match waiting {
        0 => "Connected devices drop for a few seconds".to_owned(),
        1 => "Applies 1 change waiting for a restart".to_owned(),
        n => format!("Applies {n} changes waiting for a restart"),
    };
    vec![
        action(
            AdminActionKind::AddSource,
            "Add a source…",
            "Libraries: a Plex library or folders on this server".into(),
        ),
        action(
            AdminActionKind::Invite,
            "Invite someone…",
            "A link or code for a new account".into(),
        ),
        action(
            AdminActionKind::CheckPaths,
            "Check media paths",
            "Every file Plex lists, read on this server".into(),
        ),
        AdminAction {
            confirm: true,
            // As `restart` requires (PX-10).
            recent_sign_in: true,
            ..action(AdminActionKind::Restart, "Restart server…", restart_line)
        },
        AdminAction {
            needs_item: true,
            ..action(
                AdminActionKind::FindSubtitles,
                "Find subtitles…",
                "Search OpenSubtitles and SubDL".into(),
            )
        },
    ]
}

/// `setting` as `admin.settingsIndex` describes it.
fn setting_index_entry(setting: &crate::config::settings::Setting) -> SettingIndexEntry {
    SettingIndexEntry {
        key: setting.key.to_owned(),
        label: setting.label.to_owned(),
        help: setting.help.to_owned(),
        area: setting_area(setting.area),
        anchor: setting.anchor(),
        advanced: setting.advanced,
    }
}

fn setting_area(area: crate::config::settings::Area) -> SettingArea {
    use crate::config::settings::Area;
    match area {
        Area::General => SettingArea::General,
        Area::Network => SettingArea::Network,
        Area::SignIn => SettingArea::SignIn,
        Area::Plex => SettingArea::Plex,
        Area::Transcoding => SettingArea::Transcoding,
        Area::Media => SettingArea::Media,
        Area::Subtitles => SettingArea::Subtitles,
        Area::Monitoring => SettingArea::Monitoring,
        Area::Experimental => SettingArea::Experimental,
        Area::Ahead => SettingArea::Ahead,
        Area::Federation => SettingArea::Federation,
        Area::Libraries => SettingArea::Libraries,
    }
}

/// `settingsSchema`: the pages of [`crate::config::schema::PAGES`], each
/// field with its setting's label, help and how it applies, its bounds,
/// and whether it is Sensitive or needs a recent sign-in.
fn settings_schema() -> SettingsSchema {
    use crate::config::schema::{self, Custom, Kind, Place, Widget};
    use crate::config::settings::{Apply, setting};
    let options = |list: &[(&str, &str, &str)]| {
        list.iter()
            .map(|(value, name, about)| SettingOption {
                value: (*value).to_owned(),
                name: (*name).to_owned(),
                about: (*about).to_owned(),
            })
            .collect()
    };
    let custom = |c: Custom| match c {
        Custom::Wan => CustomField::Wan,
        Custom::WanSwitch => CustomField::WanSwitch,
        Custom::Pkarr => CustomField::Pkarr,
        Custom::Budget => CustomField::Budget,
        Custom::Gpus => CustomField::Gpus,
        Custom::VideoCodecs => CustomField::VideoCodecs,
        Custom::Oidc => CustomField::Oidc,
        Custom::Redirects => CustomField::Redirects,
        Custom::Headers => CustomField::Headers,
        Custom::PlexToken => CustomField::PlexToken,
        Custom::MetricsFrom => CustomField::MetricsFrom,
        Custom::Libraries => CustomField::Libraries,
        Custom::PathMapping => CustomField::PathMapping,
    };
    let mut anchored = std::collections::HashSet::new();
    let pages = schema::PAGES
        .iter()
        .map(|page| SchemaPage {
            slug: page.slug.to_owned(),
            area: setting_area(page.area),
            name: page.name.to_owned(),
            line: page.line.to_owned(),
            place: match page.place {
                Place::Settings => SchemaPlace::Settings,
                Place::Federation => SchemaPlace::Federation,
                Place::Libraries => SchemaPlace::Libraries,
            },
            sections: page
                .sections
                .iter()
                .map(|section| SchemaSection {
                    name: section.name.to_owned(),
                    help: section.help.to_owned(),
                    kind: match section.kind {
                        Kind::Plain => SectionKind::Plain,
                        Kind::Advanced => SectionKind::Advanced,
                        Kind::Sensitive => SectionKind::Sensitive,
                    },
                    fields: section
                        .fields
                        .iter()
                        .map(|(key, widget)| {
                            let s = setting(key).expect("every field is a setting's");
                            let mut field = SchemaField {
                                key: s.key.to_owned(),
                                label: s.label.to_owned(),
                                help: s.help.to_owned(),
                                // The first place a setting is holds its anchor.
                                anchor: anchored.insert(s.key).then(|| s.anchor()),
                                apply: match s.apply {
                                    Apply::Live => SettingApply::Live,
                                    Apply::Restart => SettingApply::Restart,
                                },
                                widget: FieldWidget::Text,
                                unit: String::new(),
                                bounds: schema::bounds(key)
                                    .map(|(min, max)| SettingBounds { min, max }),
                                options: Vec::new(),
                                add_label: None,
                                env_example: None,
                                custom: None,
                                risk: schema::risk(key).map(str::to_owned),
                                recent_sign_in: sensitive_setting(key),
                            };
                            match *widget {
                                Widget::Text => {}
                                Widget::Secret => field.widget = FieldWidget::Secret,
                                Widget::EnvRef(example) => {
                                    field.widget = FieldWidget::EnvRef;
                                    field.env_example = Some(example.to_owned());
                                }
                                Widget::Number(unit) => {
                                    field.widget = FieldWidget::Number;
                                    field.unit = unit.to_owned();
                                }
                                Widget::Gib => field.widget = FieldWidget::Gib,
                                Widget::Switch => field.widget = FieldWidget::Switch,
                                Widget::Choice(list) => {
                                    field.widget = FieldWidget::Choice;
                                    field.options = options(list);
                                }
                                Widget::Many(list) => {
                                    field.widget = FieldWidget::Many;
                                    field.options = list
                                        .iter()
                                        .map(|(value, name)| SettingOption {
                                            value: (*value).to_owned(),
                                            name: (*name).to_owned(),
                                            about: String::new(),
                                        })
                                        .collect();
                                }
                                Widget::List(add) => {
                                    field.widget = FieldWidget::List;
                                    field.add_label = Some(add.to_owned());
                                }
                                Widget::Custom(c) => {
                                    field.widget = FieldWidget::Custom;
                                    field.custom = Some(custom(c));
                                }
                            }
                            field
                        })
                        .collect(),
                })
                .collect(),
        })
        .collect();
    SettingsSchema { pages }
}

#[cfg(test)]
mod lookup_document_tests {
    use super::LookupDocument;

    fn listed(document: LookupDocument) -> Vec<&'static str> {
        [
            "203.0.114.7",
            "2a01:4f8::7",
            "192.168.1.10",
            "10.0.0.2",
            "172.16.0.1",
            "100.64.1.1",
            "169.254.1.1",
            "fd00::1",
            "fe80::1",
            "127.0.0.1",
            "::1",
            "::ffff:127.0.0.1",
        ]
        .into_iter()
        .filter(|ip| document.lists(ip.parse().unwrap()))
        .collect()
    }

    #[test]
    fn by_default_only_public_addresses_are_listed() {
        assert_eq!(
            listed(LookupDocument::Public),
            ["203.0.114.7", "2a01:4f8::7"]
        );
    }

    #[test]
    fn with_private_on_every_address_but_loopback_is_listed() {
        assert_eq!(
            listed(LookupDocument::WithPrivate),
            [
                "203.0.114.7",
                "2a01:4f8::7",
                "192.168.1.10",
                "10.0.0.2",
                "172.16.0.1",
                "100.64.1.1",
                "169.254.1.1",
                "fd00::1",
                "fe80::1",
            ]
        );
    }

    #[test]
    fn off_lists_nothing() {
        assert!(listed(LookupDocument::Off).is_empty());
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made with blocking calls"
)]
mod tests {
    use super::*;

    /// The areas the server removes files from ask for a recent sign-in.
    #[test]
    fn the_copy_and_download_areas_need_a_recent_sign_in() {
        for key in ["optimized.dir", "optimized.max_size_mb", "downloads.dir"] {
            assert!(sensitive_setting(key), "{key}");
        }
    }

    #[test]
    fn the_build_s_revision_is_what_the_build_named_or_none() {
        assert_eq!(revision(Some("9f3c2a1")).as_deref(), Some("9f3c2a1"));
        assert_eq!(
            revision(Some(" 9f3c2a1-dirty\n")).as_deref(),
            Some("9f3c2a1-dirty")
        );
        // nix sets the variable empty when the tree has no revision.
        assert_eq!(revision(Some("")), None);
        assert_eq!(revision(None), None);
    }

    #[test]
    fn a_code_reads_in_groups_and_matches_however_it_is_typed() {
        let code = SetupCode::new("K7QDM2XP9RTB");
        assert_eq!(code.to_string(), "K7QD-M2XP-9RTB");
        assert!(code.matches("k7qd-m2xp-9rtb"));
        assert!(code.matches("K7QD M2XP 9RTB"));
        assert!(!code.matches("K7QD-M2XP-9RTC"));
        assert!(!code.matches(""));
    }

    #[test]
    fn a_loopback_peer_is_no_source_and_any_other_is_its_address() {
        let source = |ip: &str| Peer(Some(ip.parse().unwrap())).source();
        assert_eq!(source("127.0.0.1"), None);
        assert_eq!(source("::1"), None);
        assert_eq!(source("::ffff:127.0.0.1"), None);
        assert_eq!(source("192.0.2.7").as_deref(), Some("192.0.2.7"));
        assert_eq!(source("::ffff:192.0.2.7").as_deref(), Some("192.0.2.7"));
        assert_eq!(source("2001:db8::7").as_deref(), Some("2001:db8::7"));
        assert_eq!(Peer(None).source(), None);
    }

    /// The API over a store of its own, and alice's session in it: what
    /// her calls carry, and the session's key in the store.
    async fn api_with_alice(test: &str) -> (AdminApi, Extensions, String, impl Sized) {
        let dir = crate::store::test_helpers::state_dir(test).await;
        let store = crate::store::Store::open(dir.as_ref())
            .await
            .unwrap()
            .with_clock(crate::clock::Clock::frozen());
        let phc = hash_password("correct horse").await.unwrap();
        store
            .add_user("alice", None, &phc, Role::Consumer)
            .await
            .unwrap();
        let auth = Auth::new(store);
        let login = auth
            .login_password("alice", "correct horse", SessionBinding::Api, None, false)
            .await
            .unwrap();
        let mut ext = Extensions::new();
        ext.insert(Bearer(login.token.expose().to_owned()));
        ext.insert(Peer(Some("127.0.0.1".parse().unwrap())));
        (api(auth), ext, login.token.hash(), dir)
    }

    /// The API over `auth`, at `https://media.example.org`.
    fn api(auth: Auth) -> AdminApi {
        let transcoding = Transcoding::new(
            spoolframe_media::sandbox::Tool::unconfined("/nonexistent/ffmpeg"),
            Vec::new(),
            std::env::temp_dir(),
        );
        let origins = Origins::Exactly("https://media.example.org".into());
        AdminApi {
            oauth: Arc::new(crate::oauth::OAuth::new(
                auth.store().clone(),
                crate::oauth::McpSwitch::default(),
            )),
            mcp: crate::oauth::McpSwitch::default(),
            library: None,
            optimized: None,
            federation: None,
            downloads: None,
            sharing: None,
            backups: None,
            optimized_titles: Arc::default(),
            auth,
            setup_code: None,
            status: Arc::new(StatusSource::new(
                ServerName::new("Den"),
                spoolframe_protocol::ServerId::from_bytes([0; 10]),
                Arc::new(transcoding),
            )),
            plex_sync: None,
            accounts: None,
            plex: Arc::default(),
            passkeys: Arc::new(Passkeys::new(
                &origins,
                &spoolframe_protocol::ServerId::from_bytes([0; 10]),
            )),
            cookies: CookiePolicy::default(),
            settings: None,
            wizard: Wizard::default(),
            oidc: Arc::default(),
            watch: None,
            artwork: None,
            metrics: None,
            logs: None,
            telemetry: None,
            playback: None,
            checks: Arc::default(),
            pins: Arc::default(),
            signed_in: Arc::default(),
            public_url: origins.public_url().map(str::to_owned),
        }
    }

    /// A reload an admin asked for runs to its end when the admin's
    /// request goes away while it waits its turn: the file read is the
    /// one the server runs with, whoever stopped listening.
    #[tokio::test]
    async fn a_reload_finishes_after_the_client_that_asked_goes_away() {
        use std::time::Duration;
        let dir = crate::store::test_helpers::state_dir("reload-left").await;
        let store = crate::store::Store::open(dir.as_ref())
            .await
            .unwrap()
            .with_clock(crate::clock::Clock::frozen());
        let root = store.add_first_admin("root", "phc").await.unwrap();
        let auth = Auth::new(store);
        let token = auth
            .open_api_session(root, crate::store::sessions::SignedInWith::Password)
            .await
            .unwrap();
        let mut ext = Extensions::new();
        ext.insert(Bearer(token.expose().to_owned()));
        ext.insert(Peer(Some("127.0.0.1".parse().unwrap())));
        let (settings, settings_dir) = crate::runtime::tests::settings(Some("")).await;
        let settings = Arc::new(settings);
        let mut api = api(auth);
        api.settings = Some(settings.clone());
        tokio::fs::write(
            settings_dir.as_ref().join("server.ucl"),
            "catalog { memory_mb = 8; }",
        )
        .await
        .unwrap();

        // The reload waits behind a change being written; its client
        // leaves meanwhile.
        let writing = crate::runtime::tests::writing_held(&settings).await;
        let asked = tokio::spawn(async move { api.config_reload(&ext).await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        asked.abort();
        assert!(asked.await.unwrap_err().is_cancelled());
        drop(writing);

        let reloaded = async {
            while settings.catalog().replies().limit() != 8 << 20 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), reloaded)
            .await
            .expect("the reload stopped with its client");
    }

    /// Whether picture subtitles are offered as text follows
    /// `subtitles.ocr` as it changes: not in `never`, and again once it
    /// is switched away from it, with no restart.
    #[tokio::test]
    async fn the_ocr_offered_follows_a_live_mode_switch() {
        use crate::subtitles::{OcrMode, OcrSettings, Subtitles};
        use spoolframe_media::sandbox::Tool;
        let (mut api, ext, _, _dir) = api_with_alice("track-preferences-ocr-live").await;
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-admin-ocr-live").await;
        let subtitles = Arc::new(
            Subtitles::new(
                spoolframe_media::ocr::Ocr::new(Tool::unconfined("tesseract"), ["eng".into()]),
                Tool::unconfined("ffmpeg"),
                Tool::unconfined("ffprobe"),
                Tool::unconfined("/nonexistent/spoolframe-server"),
                &OcrSettings {
                    mode: OcrMode::Never,
                    threads: 1,
                    cache_bytes: 1 << 20,
                    cache_dir: dir.as_ref().join("subtitles"),
                },
            )
            .unwrap(),
        );
        let transcoding = api.status.transcoding.clone();
        api.status = Arc::new(
            StatusSource::new(
                ServerName::new("Den"),
                spoolframe_protocol::ServerId::from_bytes([0; 10]),
                transcoding,
            )
            .with_subtitles(subtitles.clone()),
        );
        assert!(!api.track_preferences(&ext).await.unwrap().ocr_offered);
        subtitles.set_mode(OcrMode::IfNotSupported);
        assert!(api.track_preferences(&ext).await.unwrap().ocr_offered);
    }

    /// The web page's setting is the one the apps read: the same row.
    #[tokio::test]
    async fn the_recently_played_preferences_set_on_the_web_are_the_apps() {
        let (api, ext, _, _dir) = api_with_alice("recently-played-preferences-web").await;
        let hidden = RecentlyPlayedPreferences {
            music: spoolframe_admin_api::RecentMusicMode::Hidden,
            ..RecentlyPlayedPreferences::default()
        };
        api.set_recently_played_preferences(&ext, hidden)
            .await
            .unwrap();
        let (_, user) = api.caller(&ext).await.unwrap();
        assert_eq!(
            api.auth
                .store()
                .recently_played_preferences(Principal::LocalUser(user.user))
                .await
                .unwrap(),
            hidden
        );
    }

    #[tokio::test]
    async fn old_web_sessions_cannot_approve_devices() {
        let (api, ext, hash, _dir) = api_with_alice("device-approval-recent").await;
        api.auth
            .store()
            .age_session(&hash, RECENT_SIGN_IN.as_secs() as i64 + 1)
            .await;
        let started = api
            .auth
            .sign_ins()
            .begin(crate::device_sign_in::Waiting {
                address: None,
                endpoint: spoolframe_protocol::EndpointKey::from_bytes([7; 32]),
                device_name: None,
                client_name: "test".into(),
                platform: spoolframe_types::Platform::Linux,
                requested_at: crate::store::now(),
                remember: false,
            })
            .unwrap()
            .unwrap();
        let error = api
            .device_sign_in_approve(&ext, started.code.clone(), false)
            .await
            .unwrap_err();
        assert_eq!(error.code(), error_code::RECENT_SIGN_IN_REQUIRED);
        assert!(api.auth.sign_ins().lookup(&started.code).is_some());
        api.auth.store().confirm_session(&hash).await.unwrap();
        api.device_sign_in_approve(&ext, started.code, false)
            .await
            .unwrap();
    }

    /// A user set up with a passkey has no password to prove it is them
    /// with, so a first password needs a recent sign-in, as a passkey does.
    #[tokio::test]
    async fn a_first_password_is_set_only_soon_after_signing_in() {
        let dir = crate::store::test_helpers::state_dir("first-password").await;
        let store = crate::store::Store::open(dir.as_ref())
            .await
            .unwrap()
            .with_clock(crate::clock::Clock::frozen());
        let root = store
            .add_first_admin_with_passkey(
                "root",
                NewPasskey {
                    handle: "handle-1",
                    credential_id: &spoolframe_protocol::CredentialId::from("cred-1"),
                    name: "iPhone",
                    credential: "{}",
                    rp_id: "media.example.org",
                },
            )
            .await
            .unwrap();
        let auth = Auth::new(store.clone());
        let token = auth
            .open_api_session(root, crate::store::sessions::SignedInWith::Password)
            .await
            .unwrap();
        let api = api(auth);
        let mut ext = Extensions::new();
        ext.insert(Bearer(token.expose().to_owned()));
        ext.insert(Peer(Some("127.0.0.1".parse().unwrap())));
        let first = || PasswordChange {
            current_password: String::new(),
            new_password: "correct horse".into(),
        };
        store
            .age_session(&token.hash(), RECENT_SIGN_IN.as_secs() as i64 + 1)
            .await;
        let stale = api.set_password(&ext, first()).await.unwrap_err();
        assert_eq!(stale.code(), error_code::RECENT_SIGN_IN_REQUIRED);
        assert!(!api.who_am_i(&ext).await.unwrap().has_password);

        store
            .age_session(&token.hash(), -(RECENT_SIGN_IN.as_secs() as i64))
            .await;
        api.set_password(&ext, first()).await.unwrap();
        api.auth
            .login_password("root", "correct horse", SessionBinding::Api, None, false)
            .await
            .unwrap();
    }

    /// A sign-in stops being recent by the store's clock, the one its
    /// sessions are stamped by (review 2026-10-11 M22): moving that clock
    /// on is enough, as for every other expiry.
    #[tokio::test]
    async fn a_sign_in_stops_being_recent_by_the_store_s_clock() {
        let dir = crate::store::test_helpers::state_dir("recent-by-clock").await;
        let clock = crate::clock::Clock::frozen();
        let store = crate::store::Store::open(dir.as_ref())
            .await
            .unwrap()
            .with_clock(clock.clone());
        let root = store.add_first_admin("root", "phc").await.unwrap();
        store
            .add_passkey(
                root,
                &spoolframe_protocol::CredentialId::from("cred-1"),
                "iPhone",
                "{}",
                "media.example.org",
            )
            .await
            .unwrap();
        let auth = Auth::new(store.clone());
        let token = auth
            .open_api_session(root, crate::store::sessions::SignedInWith::Password)
            .await
            .unwrap();
        let api = api(auth);
        let mut ext = Extensions::new();
        ext.insert(Bearer(token.expose().to_owned()));
        ext.insert(Peer(Some("127.0.0.1".parse().unwrap())));
        clock.advance(RECENT_SIGN_IN + std::time::Duration::from_secs(1));
        let stale = api.password_remove(&ext).await.unwrap_err();
        assert_eq!(stale.code(), error_code::RECENT_SIGN_IN_REQUIRED);
    }

    /// Removing a password, the caller's or a user's, needs a recent
    /// sign-in; and the last admin with a password keeps it.
    #[tokio::test]
    async fn a_password_is_removed_only_soon_after_signing_in() {
        let dir = crate::store::test_helpers::state_dir("remove-password-api").await;
        let store = crate::store::Store::open(dir.as_ref())
            .await
            .unwrap()
            .with_clock(crate::clock::Clock::frozen());
        let root = store.add_first_admin("root", "phc").await.unwrap();
        store
            .add_passkey(
                root,
                &spoolframe_protocol::CredentialId::from("cred-1"),
                "iPhone",
                "{}",
                "media.example.org",
            )
            .await
            .unwrap();
        let alice = store
            .add_user("alice", None, "phc", Role::Admin)
            .await
            .unwrap();
        store
            .add_passkey(
                alice,
                &spoolframe_protocol::CredentialId::from("cred-2"),
                "Pixel",
                "{}",
                "media.example.org",
            )
            .await
            .unwrap();
        let auth = Auth::new(store.clone());
        let token = auth
            .open_api_session(root, crate::store::sessions::SignedInWith::Password)
            .await
            .unwrap();
        let api = api(auth);
        let mut ext = Extensions::new();
        ext.insert(Bearer(token.expose().to_owned()));
        ext.insert(Peer(Some("127.0.0.1".parse().unwrap())));
        store
            .age_session(&token.hash(), RECENT_SIGN_IN.as_secs() as i64 + 1)
            .await;
        let stale = api.password_remove(&ext).await.unwrap_err();
        assert_eq!(stale.code(), error_code::RECENT_SIGN_IN_REQUIRED);
        let stale = api
            .user_remove_password(&ext, "alice".into())
            .await
            .unwrap_err();
        assert_eq!(stale.code(), error_code::RECENT_SIGN_IN_REQUIRED);

        store
            .age_session(&token.hash(), -(RECENT_SIGN_IN.as_secs() as i64))
            .await;
        api.user_remove_password(&ext, "alice".into())
            .await
            .unwrap();
        // Root is now the last admin with a password.
        let last = api.password_remove(&ext).await.unwrap_err();
        assert_eq!(last.code(), error_code::LAST_ADMIN);
        assert!(api.who_am_i(&ext).await.unwrap().has_password);
    }

    /// P3-03: a sensitive change needs a sign-in, or a confirmation, within
    /// the last 10 minutes.
    #[tokio::test]
    async fn a_passkey_is_added_or_removed_only_soon_after_signing_in() {
        let (api, ext, session, _dir) = api_with_alice("recent").await;
        let store = api.auth.store().clone();
        let half = RECENT_SIGN_IN.as_secs() as i64 / 2;
        store.age_session(&session, half).await;
        api.passkey_add_begin(&ext).await.unwrap();

        let (_, alice) = api.caller(&ext).await.unwrap();
        store
            .add_passkey(
                alice.user,
                &spoolframe_protocol::CredentialId::from("cred-1"),
                "MacBook",
                "{}",
                "media.example.org",
            )
            .await
            .unwrap();
        store.age_session(&session, half + 1).await;
        let stale = api.passkey_add_begin(&ext).await.unwrap_err();
        assert_eq!(stale.code(), error_code::RECENT_SIGN_IN_REQUIRED);
        let stale = api.passkey_remove(&ext, "cred-1".into()).await.unwrap_err();
        assert_eq!(stale.code(), error_code::RECENT_SIGN_IN_REQUIRED);
        // What is not sensitive still works.
        api.passkey_rename(&ext, "cred-1".into(), "Laptop".into())
            .await
            .unwrap();
        assert_eq!(api.passkeys(&ext).await.unwrap()[0].name, "Laptop");

        // A wrong password confirms nothing.
        let wrong = api
            .confirm_password(&ext, "battery staple".into())
            .await
            .unwrap_err();
        assert_eq!(wrong.code(), error_code::INVALID_CREDENTIALS);
        let stale = api.passkey_remove(&ext, "cred-1".into()).await.unwrap_err();
        assert_eq!(stale.code(), error_code::RECENT_SIGN_IN_REQUIRED);

        api.confirm_password(&ext, "correct horse".into())
            .await
            .unwrap();
        api.passkey_remove(&ext, "cred-1".into()).await.unwrap();
        assert_eq!(api.passkeys(&ext).await.unwrap(), []);
        api.passkey_add_begin(&ext).await.unwrap();
    }

    /// P3-03: the PIN guards the user's devices, so setting, removing or
    /// no longer asking for it is a sensitive change; asking for it on a
    /// device is not.
    #[tokio::test]
    async fn the_pin_is_changed_only_soon_after_signing_in() {
        let (api, ext, session, _dir) = api_with_alice("recent-pin").await;
        let store = api.auth.store().clone();
        let (_, alice) = api.caller(&ext).await.unwrap();
        let tv = "ab".repeat(32);
        store
            .create_session(
                "tv",
                alice.user,
                &SessionBinding::Endpoint {
                    endpoint_id: tv.parse().unwrap(),
                    device_name: Some("TV".into()),
                    platform: spoolframe_types::Platform::Tvos,
                },
                i64::MAX / 2,
                None,
            )
            .await
            .unwrap();
        api.pin_set(&ext, "43210".into()).await.unwrap();
        // Set here, it is as long for the client protocol's WhoAmI.
        assert_eq!(
            store.pin_info(alice.user).await.unwrap(),
            Some(crate::store::pins::PinInfo { digits: Some(5) })
        );
        store
            .age_session(&session, RECENT_SIGN_IN.as_secs() as i64 + 1)
            .await;
        let recent = |r: RpcResult<()>| {
            assert_eq!(r.unwrap_err().code(), error_code::RECENT_SIGN_IN_REQUIRED);
        };
        recent(api.pin_set(&ext, "1234".into()).await);
        recent(api.pin_clear(&ext).await);
        api.set_pin_required(&ext, tv.clone(), true).await.unwrap();
        recent(api.set_pin_required(&ext, tv.clone(), false).await);
        assert!(api.devices(&ext).await.unwrap()[0].pin_required);
        assert!(api.who_am_i(&ext).await.unwrap().has_pin);

        api.confirm_password(&ext, "correct horse".into())
            .await
            .unwrap();
        api.set_pin_required(&ext, tv, false).await.unwrap();
        api.pin_clear(&ext).await.unwrap();
        assert!(!api.who_am_i(&ext).await.unwrap().has_pin);
    }

    /// P3-03: a password change from a session signed in long ago asks
    /// for the current password, and goes through with it.
    #[tokio::test]
    async fn an_old_session_changes_the_password_only_with_the_current_one() {
        let (api, ext, session, _dir) = api_with_alice("old-password").await;
        api.auth
            .store()
            .age_session(&session, RECENT_SIGN_IN.as_secs() as i64 * 6)
            .await;
        let change = |current: &str| PasswordChange {
            current_password: current.into(),
            new_password: "battery staple".into(),
        };
        let wrong = api.set_password(&ext, change("guess")).await.unwrap_err();
        assert_eq!(wrong.code(), error_code::INVALID_CREDENTIALS);
        api.set_password(&ext, change("correct horse"))
            .await
            .unwrap();
        let old = api
            .auth
            .login_password("alice", "correct horse", SessionBinding::Api, None, false)
            .await;
        assert!(matches!(old, Err(LoginError::InvalidCredentials)));
    }

    #[test]
    fn a_wildcard_listener_answers_on_every_address_of_its_family() {
        let host: Vec<IpAddr> = [
            "127.0.0.1",
            "192.168.1.20",
            "::1",
            "fe80::1",
            "fd00::20",
            "10.0.0.5",
        ]
        .iter()
        .map(|a| a.parse().unwrap())
        .collect();
        assert_eq!(
            urls("0.0.0.0:7421".parse().unwrap(), &host),
            [
                "http://192.168.1.20:7421/",
                "http://10.0.0.5:7421/",
                "http://127.0.0.1:7421/"
            ]
        );
        assert_eq!(
            urls("[::]:7421".parse().unwrap(), &host),
            [
                "http://192.168.1.20:7421/",
                "http://10.0.0.5:7421/",
                "http://[fd00::20]:7421/",
                "http://127.0.0.1:7421/",
                "http://[::1]:7421/"
            ]
        );
        assert_eq!(
            urls("127.0.0.1:7421".parse().unwrap(), &host),
            ["http://127.0.0.1:7421/"]
        );
    }

    #[test]
    fn this_host_has_a_loopback_address() {
        assert!(
            host_addresses().iter().any(IpAddr::is_loopback),
            "{:?}",
            host_addresses()
        );
    }

    #[test]
    fn generated_codes_use_the_unambiguous_alphabet() {
        let code = SetupCode::generate().unwrap();
        assert_eq!(code.0.len(), spoolframe_protocol::invite::CODE_LEN);
        assert!(
            code.0
                .bytes()
                .all(|b| spoolframe_protocol::invite::CODE_ALPHABET.contains(&b))
        );
        assert_ne!(SetupCode::generate().unwrap(), code);
    }

    /// What the log tests sign in with, and the cookie a browser sends
    /// beside the session's.
    const PASSWORD: &str = "sentinel-password-5c1f";
    const OTHER_COOKIE: &str = "sentinel-cookie-9b2e";

    /// `subscriber` as the process's, writing to what it returns: for
    /// the listener's worker threads too. Its test runs alone, as tracing
    /// decides once per call site.
    fn log_into<S>(
        subscriber: impl FnOnce(crate::test_support::Captured) -> S,
    ) -> crate::test_support::Captured
    where
        S: tracing::Subscriber + Send + Sync + 'static,
    {
        let log = crate::test_support::Captured::default();
        tracing::subscriber::set_global_default(subscriber(log.clone())).unwrap();
        tracing::trace!("the log is at trace");
        log
    }

    /// A trace-level plain subscriber: no filter of the server's.
    fn everything(
        log: crate::test_support::Captured,
    ) -> impl tracing::Subscriber + Send + Sync + 'static {
        use tracing_subscriber::layer::SubscriberExt as _;
        tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::new("trace"))
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(log),
            )
    }

    /// `log` as text, checked to hold trace lines.
    fn text(log: &crate::test_support::Captured) -> String {
        let text = String::from_utf8(log.0.lock().clone()).unwrap();
        assert!(text.contains("the log is at trace"), "{text}");
        text
    }

    /// An admin listener over a store with alice in it, her password
    /// [`PASSWORD`], run by `run` on a runtime of its own.
    fn with_listener<T>(run: impl AsyncFnOnce(SocketAddr) -> T) -> T {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let dir = crate::store::test_helpers::state_dir("admin-log").await;
            let store = crate::store::Store::open(dir.as_ref()).await.unwrap();
            let phc = hash_password(PASSWORD).await.unwrap();
            store
                .add_user("alice", None, &phc, Role::Consumer)
                .await
                .unwrap();
            let api = api(Auth::new(store));
            let (addr, handle) = crate::admin_http::serve(
                "127.0.0.1:0".parse().unwrap(),
                api.clone(),
                methods(&api),
                Origins::default(),
                TrustedProxies::default(),
            )
            .await
            .unwrap();
            let out = run(addr).await;
            handle.stop().unwrap();
            handle.stopped().await;
            drop(dir);
            out
        })
    }

    /// Signed in as the CLI signs in: the session's token.
    async fn cli_sign_in(addr: SocketAddr) -> String {
        use spoolframe_admin_api::MeApiClient as _;
        crate::admin_cli::connect(addr, None)
            .await
            .unwrap()
            .login(spoolframe_admin_api::Credentials {
                username: "alice".into(),
                password: PASSWORD.into(),
            })
            .await
            .unwrap()
            .token
    }

    /// A call as a browser makes one, with `token` in its cookie beside
    /// [`OTHER_COOKIE`], or as `bearer` when given.
    async fn call_with(addr: SocketAddr, token: &str, bearer: Option<&str>) {
        use spoolframe_admin_api::MeApiClient as _;
        let mut headers = jsonrpsee::ws_client::HeaderMap::new();
        headers.insert(
            "cookie",
            format!(
                "other={OTHER_COOKIE}; {}={token}",
                crate::admin_http::COOKIE
            )
            .parse()
            .unwrap(),
        );
        if let Some(bearer) = bearer {
            headers.insert("authorization", format!("Bearer {bearer}").parse().unwrap());
        }
        // Whether the call is let through does not matter here.
        let _ = jsonrpsee::ws_client::WsClientBuilder::default()
            .set_rpc_middleware(jsonrpsee::ws_client::RpcServiceBuilder::new())
            .set_headers(headers)
            .build(format!("ws://{addr}"))
            .await
            .unwrap()
            .who_am_i()
            .await;
    }

    /// The server's own logging, at `-vv`: no secret of a sign-in or of
    /// the calls after it is in it.
    #[test]
    fn the_server_s_log_holds_no_secret() {
        if !crate::test_support::alone(module_path!(), "the_server_s_log_holds_no_secret") {
            return;
        }
        let log = log_into(|log| {
            crate::logs::subscriber(
                tracing_subscriber::registry(),
                crate::logs::filter(2, None),
                log,
                false,
                Arc::new(crate::logs::LogRing::new(10)),
            )
        });
        let token = with_listener(async |addr| {
            let token = cli_sign_in(addr).await;
            crate::admin_cli::connect(addr, Some(&token)).await.unwrap();
            call_with(addr, &token, None).await;
            token
        });
        let text = text(&log);
        for (what, secret) in [
            ("password", PASSWORD),
            ("token", &token),
            ("cookie", OTHER_COOKIE),
        ] {
            assert!(!text.contains(secret), "the {what} is in the log:\n{text}");
        }
    }

    /// The CLI's client logs nothing of what it sends, under any filter.
    #[test]
    fn the_cli_s_client_keeps_its_calls_out_of_the_log() {
        if !crate::test_support::alone(
            module_path!(),
            "the_cli_s_client_keeps_its_calls_out_of_the_log",
        ) {
            return;
        }
        let log = log_into(everything);
        with_listener(cli_sign_in);
        let text = text(&log);
        assert!(!text.contains(PASSWORD), "{text}");
    }

    /// The RPC service is given no cookie and no Bearer header, under
    /// any filter.
    #[test]
    fn the_rpc_service_gets_only_the_headers_it_needs() {
        if !crate::test_support::alone(
            module_path!(),
            "the_rpc_service_gets_only_the_headers_it_needs",
        ) {
            return;
        }
        const BEARER: &str = "sentinel-bearer-3d7a";
        let log = log_into(everything);
        with_listener(async |addr| call_with(addr, "a-session", Some(BEARER)).await);
        let text = text(&log);
        assert!(!text.contains(OTHER_COOKIE), "{text}");
        assert!(!text.contains(BEARER), "{text}");
    }
}

#[cfg(test)]
mod settings_schema_tests {
    use super::*;

    /// A Sensitive setting asks "Confirm it's you" in the web UI: the
    /// server must ask for the recent sign-in too, or the confirm would
    /// guard nothing.
    #[test]
    fn every_sensitive_field_needs_a_recent_sign_in() {
        let schema = settings_schema();
        let risky: Vec<&SchemaField> = schema
            .pages
            .iter()
            .flat_map(|p| &p.sections)
            .flat_map(|s| &s.fields)
            .filter(|f| f.risk.is_some())
            .collect();
        assert_eq!(risky.len(), 8, "the seven, network.wan twice");
        for field in risky {
            assert!(field.recent_sign_in, "{}", field.key);
        }
    }
}
