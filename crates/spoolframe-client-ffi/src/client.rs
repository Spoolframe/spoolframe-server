//! This device: its saved servers, the ones heard on the LAN, and signing
//! in.

use std::net::SocketAddr;
use std::sync::Arc;

use spoolframe_client_sdk::{
    self as sdk, ConnectionState, DomainLookup, Experimental, FinishPasskeySignIn, InviteInfo,
    InviteLookup, LanServerInfo, PasskeyRequest, Reachability, ServerEntry, ServerEvent,
    ServerLookup, TrustedProfile, types::Platform,
};
use tokio::sync::Mutex;

use crate::error::{SpoolError, invalid};
use crate::pairing::{SpoolPairing, SpoolPairingOffer};
use crate::portable::SpoolPortable;
use crate::runtime::run;
use crate::session::SpoolSession;
use crate::storage::{Bridge, CoreStorage, FileStorage};
use crate::trace::TraceContextSource;
use crate::values::{DeviceCapabilities, ScreenCapabilities};

/// What the app says about this device.
#[derive(Debug, Clone, uniffi::Record)]
pub struct DeviceSpec {
    /// What the device calls itself ("Andrey's iPhone"); shown in the
    /// server's session lists.
    pub name: String,
    pub client_name: String,
    pub client_version: String,
    /// What kind of client this is: `Ios`, `Tvos`, `Macos`, `Android`.
    pub platform: Platform,
    /// What this device's player can play.
    pub capabilities: DeviceCapabilities,
    /// Reach servers through the relays they name when they can't be
    /// dialled directly. The value at start: `set_relays` changes it while
    /// running. The core does not save it; the app does.
    pub relays: bool,
    /// What experimental features to ask servers for: playbacks over
    /// their own HTTP port too, for AirPlay (`http_playback`), and paired
    /// servers' libraries (`federation`).
    pub experimental: Experimental,
    /// Where downloads are kept: a directory excluded from backup. `None`
    /// downloads nothing (tvOS).
    #[uniffi(default = None)]
    pub downloads_dir: Option<String>,
    /// Keep up to this many catalog reads (Home, the libraries, their
    /// pages, items' details, the playlists) in memory, answered at once
    /// and read again behind the screen once old; `SpoolSession`'s
    /// `watch_catalog` says which came back different. `None`: off, every
    /// read asks the server. `catalog_cache_capacity()` is the SDK's
    /// suggestion.
    #[uniffi(default = None)]
    pub catalog_cache: Option<u32>,
    /// The device's language, as BCP 47 (`en-US`): what a saved `device`
    /// in track preferences stands for. It chooses nothing by itself.
    #[uniffi(default = None)]
    pub language: Option<String>,
    /// Name `spoolframe:meta-libraries` (P9-12): `libraries()` lists
    /// Movies, Shows and Music, each with the sources the person may see
    /// (`Library.sources`), rather than each source as a library. Off by
    /// default; every other feature the core knows is named either way.
    #[uniffi(default = false)]
    pub meta_libraries: bool,
}

/// The protocol version this core speaks, for Settings › About beside
/// the server's.
#[uniffi::export]
pub fn protocol_version() -> u32 {
    spoolframe_protocol::PROTOCOL_VERSION
}

/// How many catalog reads the SDK suggests keeping
/// (`DeviceSpec.catalog_cache`).
#[uniffi::export]
pub fn catalog_cache_capacity() -> u32 {
    crate::values::count(sdk::CacheConfig::default().capacity)
}

/// The SDK's options for `device`, each request's trace from `trace`.
fn options_of(
    device: &DeviceSpec,
    trace: Option<Arc<dyn TraceContextSource>>,
) -> sdk::ClientOptions {
    let mut options = sdk::ClientOptions {
        relays: device.relays,
        experimental: device.experimental,
        downloads_dir: device.downloads_dir.as_ref().map(std::path::PathBuf::from),
        catalog_cache: device.catalog_cache.map(|capacity| sdk::CacheConfig {
            capacity: capacity as usize,
        }),
        language: device.language.clone(),
        trace: trace.map(crate::trace::source),
        ..sdk::ClientOptions::default()
    };
    if device.meta_libraries {
        options = options.meta_libraries();
    }
    options
}

/// A profile that signs in as a portable identity.
#[derive(Debug, Clone, uniffi::Record)]
pub struct PortableProfile {
    pub username: String,
    pub display_name: String,
    /// Hex.
    pub identity: String,
    pub identity_fingerprint: String,
}

/// A profile kept on this device for a server, however it signs in:
/// read from what the device keeps, so it works offline.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SavedProfileName {
    pub username: String,
    pub display_name: String,
    /// The server's admin, as the server last said.
    pub admin: bool,
    /// The server ended this profile's session (it expired, was revoked,
    /// or an admin reset the password): choosing it signs in again, the
    /// way `method` says. False while a session is kept, which the server
    /// may still have ended since; `SpoolClient.profiles` asks it.
    pub session_ended: bool,
    /// How their last sign-in on this device was made, so signing in
    /// again offers the same. None when none is recorded.
    pub method: Option<sdk::SignInMethod>,
    /// With `method` `Portable`: the identity to sign in again with
    /// (`sign_in_portable`, no password asked), hex, as
    /// `PortableProfile.identity`.
    pub portable: Option<String>,
    /// That identity's fingerprint, as `PortableProfile.identity_fingerprint`.
    pub portable_fingerprint: Option<String>,
}

/// A portable identity as the FFI gives it: its id (hex), and its
/// fingerprint.
fn identity_strings(id: sdk::PortableUserId) -> (String, String) {
    (id.to_string(), id.fingerprint())
}

impl From<sdk::SavedProfile> for SavedProfileName {
    fn from(p: sdk::SavedProfile) -> Self {
        let (portable, portable_fingerprint) = p.portable.map(identity_strings).unzip();
        Self {
            session_ended: p.sign_in == sdk::ProfileSignIn::Password,
            method: p.method,
            portable,
            portable_fingerprint,
            username: p.username,
            display_name: p.display_name,
            admin: p.admin,
        }
    }
}

/// This device. One per app.
/// What `redeem_invite_portable` did.
#[derive(uniffi::Record)]
pub struct PortableInviteRedeemed {
    pub session: Arc<SpoolSession>,
    /// The identity had access there already (granted before, or tied
    /// to an account): the invite kept its use. "You already had access."
    pub already_granted: bool,
}

#[derive(uniffi::Object)]
pub struct SpoolClient {
    pub(crate) client: sdk::Client,
}

/// A client the SDK opened, as the apps hold it: for Rust that drives
/// the FFI's calls itself (the server's tests).
impl From<sdk::Client> for SpoolClient {
    fn from(client: sdk::Client) -> Self {
        Self { client }
    }
}

pub(crate) fn addrs(text: &[String]) -> Result<Vec<SocketAddr>, SpoolError> {
    text.iter()
        .map(|a| a.parse::<SocketAddr>().map_err(|e| invalid(a, e)))
        .collect()
}

fn session(session: sdk::Session) -> Arc<SpoolSession> {
    Arc::new(SpoolSession::new(session))
}

impl SpoolClient {
    async fn open_on(
        storage: Arc<dyn CoreStorage>,
        device: DeviceSpec,
        trace: Option<Arc<dyn TraceContextSource>>,
    ) -> Result<Arc<Self>, SpoolError> {
        // `SPOOLFRAME_RUST_LOG=<filter>` (e.g. `spoolframe_client_sdk=debug`):
        // the core's own log to stderr, for debugging. Nothing in a shipped
        // app sets it.
        if let Ok(filter) = std::env::var("SPOOLFRAME_RUST_LOG") {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
                .with_writer(std::io::stderr)
                .try_init();
        }
        let options = options_of(&device, trace);
        let device = sdk::Device {
            name: device.name,
            client_name: device.client_name,
            client_version: device.client_version,
            platform: device.platform,
            capabilities: device.capabilities.into(),
        };
        let storage: Arc<dyn sdk::Storage> = Arc::new(Bridge(storage));
        let client = run(sdk::Client::open_with_options(storage, device, options)).await?;
        Ok(Arc::new(Self { client }))
    }
}

#[uniffi::export]
impl SpoolClient {
    /// Open this device: its key from `storage` (made on first start), and
    /// an endpoint that listens for servers on the LAN without announcing
    /// itself. With `trace`, each request carries the app's current span
    /// (`TraceContextSource`), so the server's span is its child; with
    /// none (the default), no trace is sent.
    #[uniffi::constructor(default(trace = None))]
    pub async fn open(
        storage: Arc<dyn CoreStorage>,
        device: DeviceSpec,
        trace: Option<Arc<dyn TraceContextSource>>,
    ) -> Result<Arc<Self>, SpoolError> {
        Self::open_on(storage, device, trace).await
    }

    /// `open` on the crate's own [`FileStorage`]. On Android prefer this:
    /// a `FileStorage` given to `open` as a `CoreStorage` is called
    /// through Kotlin and back. That works (its cipher is called on a
    /// thread of its own, never nested in the Kotlin call, which once
    /// aborted ART), but here the cipher is the one callback.
    #[uniffi::constructor(default(trace = None))]
    pub async fn open_files(
        storage: Arc<FileStorage>,
        device: DeviceSpec,
        trace: Option<Arc<dyn TraceContextSource>>,
    ) -> Result<Arc<Self>, SpoolError> {
        Self::open_on(storage, device, trace).await
    }

    /// Show a pairing code as this device, called `name`: only with
    /// guests allowed (`Pairing { NotAllowed }`), one at a time.
    pub async fn start_pairing(&self, name: String) -> Result<Arc<SpoolPairing>, SpoolError> {
        let client = self.client.clone();
        let pairing = run(async move { client.start_pairing(&name).await }).await?;
        Ok(Arc::new(SpoolPairing(Arc::new(pairing))))
    }

    /// Reach the device whose code `link` is, to authorize it for
    /// `identity` (hex), whose root this phone holds.
    pub async fn scan_pairing(
        &self,
        link: String,
        identity: String,
    ) -> Result<Arc<SpoolPairingOffer>, SpoolError> {
        let identity = crate::portable::identity(&identity)?;
        let client = self.client.clone();
        let offer = run(async move { client.scan_pairing(&link, identity).await }).await?;
        Ok(Arc::new(SpoolPairingOffer(Arc::new(offer))))
    }

    /// The portable identities on this device.
    pub fn portable(&self) -> Arc<SpoolPortable> {
        Arc::new(SpoolPortable(
            self.client.portable(),
            Some(self.client.clone()),
        ))
    }

    /// The screen as it is now: its mode (height, frame rate), HDR and bit
    /// depth. Say it once after `open` and again whenever it changes; every
    /// plan, open and re-plan that names no `display` of its own sends it,
    /// so a mode switch counts from the next plan. `None` forgets it.
    /// `DeviceSpec.capabilities` stays the decoders' limits.
    pub fn set_display(&self, display: Option<ScreenCapabilities>) {
        self.client.set_display(display.map(Into::into));
    }

    /// This device's key, hex.
    pub fn id(&self) -> String {
        self.client.id()
    }

    /// Saved servers first, then ones heard on the LAN, each by name.
    pub async fn servers(&self) -> Result<Vec<ServerEntry>, SpoolError> {
        let client = self.client.clone();
        Ok(run(async move { client.servers().await }).await?)
    }

    /// Server `endpoint_id` as `servers()` lists it; `None` for one
    /// neither saved nor heard on the LAN, as for text that is not a key.
    pub async fn server(&self, endpoint_id: String) -> Result<Option<ServerEntry>, SpoolError> {
        let Ok(key) = sdk::parse_server_key(&endpoint_id) else {
            return Ok(None);
        };
        let client = self.client.clone();
        Ok(run(async move { client.server(&key).await }).await?)
    }

    /// The servers heard on the LAN now, saved or not, by name.
    pub async fn servers_on_network(&self) -> Result<Vec<ServerEntry>, SpoolError> {
        let client = self.client.clone();
        Ok(run(async move { client.servers_on_network().await }).await?)
    }

    /// `servers()` again on each change to it.
    pub fn watch_servers(&self) -> Arc<ServerWatch> {
        Arc::new(ServerWatch {
            client: self.client.downgrade(),
            changes: Arc::new(Mutex::new(self.client.watch_servers())),
        })
    }

    /// Server `endpoint_id`'s connection state, sign-outs and a needed
    /// update, as one stream: what a connection banner shows.
    pub fn watch_server(&self, endpoint_id: String) -> Result<Arc<ServerEventWatch>, SpoolError> {
        let events = self
            .client
            .server_events(&sdk::parse_server_key(&endpoint_id)?)?;
        Ok(Arc::new(ServerEventWatch {
            current: events.current(),
            events: Arc::new(Mutex::new(events)),
        }))
    }

    /// Addresses to dial a server at, beside what the LAN says
    /// ("host:port").
    pub fn add_address(&self, endpoint_id: String, addrs: Vec<String>) -> Result<(), SpoolError> {
        let addrs = self::addrs(&addrs)?;
        Ok(self
            .client
            .add_address(&sdk::parse_server_key(&endpoint_id)?, addrs)?)
    }

    /// Reach a server and hear who it is (before it's pinned, only
    /// `Hello`).
    pub async fn connect(&self, endpoint_id: String) -> Result<ServerEntry, SpoolError> {
        let client = self.client.clone();
        Ok(run(async move { client.connect(&sdk::parse_server_key(&endpoint_id)?).await }).await?)
    }

    /// Save a server with its key pinned, `verified` if the user confirmed
    /// its fingerprint.
    pub async fn pin(
        &self,
        endpoint_id: String,
        verified: bool,
    ) -> Result<ServerEntry, SpoolError> {
        let client = self.client.clone();
        Ok(run(async move {
            client
                .pin(&sdk::parse_server_key(&endpoint_id)?, verified)
                .await
        })
        .await?)
    }

    /// Replace saved server `saved_id`'s pin with `new_id`, after the user
    /// checked the new fingerprint. Its sessions are forgotten.
    pub async fn trust_new_identity(
        &self,
        saved_id: String,
        new_id: String,
    ) -> Result<ServerEntry, SpoolError> {
        let client = self.client.clone();
        let (saved_id, new_id) = (
            sdk::parse_server_key(&saved_id)?,
            sdk::parse_server_key(&new_id)?,
        );
        Ok(run(async move { client.trust_new_identity(&saved_id, &new_id).await }).await?)
    }

    /// What this device knows of reaching `endpoint_id`: addresses,
    /// relays, lookups and their results, the last dial, the paths live
    /// now. Never dials. `UnknownServer` for one never seen.
    pub async fn reachability(&self, endpoint_id: String) -> Result<Reachability, SpoolError> {
        let client = self.client.clone();
        Ok(run(async move {
            client
                .reachability(&sdk::parse_server_key(&endpoint_id)?)
                .await
        })
        .await?)
    }

    /// The device's "Use relays" now: what every server with no choice of
    /// its own (`set_server_relays` `None`) follows.
    pub fn relays(&self) -> bool {
        self.client.relays()
    }

    /// The device's "Use relays" from now on, at once: every server with
    /// no choice of its own follows it, its open connection closes and the
    /// next request dials again. One with a choice keeps it. Not saved:
    /// the app keeps it and passes it as `DeviceSpec.relays` next start.
    pub async fn set_relays(&self, relays: bool) -> Result<(), SpoolError> {
        let client = self.client.clone();
        Ok(run(async move { client.set_relays(relays).await }).await?)
    }

    /// Saved server `endpoint_id`'s "Use relays": `None` follows the
    /// device's switch. Its open connection closes; the next request dials
    /// again.
    pub async fn set_server_relays(
        &self,
        endpoint_id: String,
        relays: Option<bool>,
    ) -> Result<(), SpoolError> {
        let client = self.client.clone();
        Ok(run(async move {
            client
                .set_server_relays(&sdk::parse_server_key(&endpoint_id)?, relays)
                .await
        })
        .await?)
    }

    /// Saved server `endpoint_id`'s relay URLs from now on. Empty gives
    /// the list back to the server (what it pushes, and an invite's).
    pub async fn set_server_relay_urls(
        &self,
        endpoint_id: String,
        relays: Vec<String>,
    ) -> Result<(), SpoolError> {
        let client = self.client.clone();
        Ok(run(async move {
            client
                .set_server_relay_urls(&sdk::parse_server_key(&endpoint_id)?, relays)
                .await
        })
        .await?)
    }

    /// Saved server `endpoint_id`'s own addresses ("ip:port"), as the
    /// user types them: dialled beside what the server tells, which never
    /// replaces them. Empty clears them. `InvalidInput` for one that
    /// isn't "ip:port"; `NotPinned` for a server not saved.
    pub async fn set_server_addresses(
        &self,
        endpoint_id: String,
        addrs: Vec<String>,
    ) -> Result<(), SpoolError> {
        let addrs = self::addrs(&addrs)?;
        let client = self.client.clone();
        Ok(run(async move {
            client
                .set_server_addresses(&sdk::parse_server_key(&endpoint_id)?, addrs)
                .await
        })
        .await?)
    }

    /// Forget a saved server and its sessions.
    pub async fn forget(&self, endpoint_id: String) -> Result<(), SpoolError> {
        let client = self.client.clone();
        Ok(run(async move { client.forget(&sdk::parse_server_key(&endpoint_id)?).await }).await?)
    }

    /// Sign in with a password, and keep the session. With `remember`
    /// ("Remember this device") the server trusts this device for the
    /// user: `resume_profile` opens it again without a password once the
    /// session ends, until they sign out here.
    pub async fn sign_in(
        &self,
        endpoint_id: String,
        username: String,
        password: String,
        remember: bool,
    ) -> Result<Arc<SpoolSession>, SpoolError> {
        let client = self.client.clone();
        let signed_in = run(async move {
            client
                .sign_in(
                    &sdk::parse_server_key(&endpoint_id)?,
                    &username,
                    &password,
                    remember,
                )
                .await
        })
        .await?;
        Ok(session(signed_in))
    }

    /// Begin a passkey sign-in; with a username, only that user's passkeys
    /// may answer.
    pub async fn begin_passkey_sign_in(
        &self,
        endpoint_id: String,
        username: Option<String>,
    ) -> Result<PasskeyRequest, SpoolError> {
        let client = self.client.clone();
        Ok(run(async move {
            client
                .begin_passkey_sign_in(&sdk::parse_server_key(&endpoint_id)?, username.as_deref())
                .await
        })
        .await?)
    }

    /// The passkey's answer: a session, kept like a password sign-in's;
    /// `remember` as for `sign_in`.
    pub async fn finish_passkey_sign_in(
        &self,
        endpoint_id: String,
        assertion: FinishPasskeySignIn,
        remember: bool,
    ) -> Result<Arc<SpoolSession>, SpoolError> {
        let client = self.client.clone();
        let signed_in = run(async move {
            client
                .finish_passkey_sign_in(&sdk::parse_server_key(&endpoint_id)?, assertion, remember)
                .await
        })
        .await?;
        Ok(session(signed_in))
    }

    /// Make `profile` the one in front: choosing it relocks the others'
    /// PINs on this connection. Call when a profile is picked, before its
    /// PIN.
    pub async fn activate_profile(&self, profile: Arc<SpoolSession>) -> Result<(), SpoolError> {
        let client = self.client.clone();
        let session = profile.session.clone();
        run(async move { client.activate_profile(&session).await.map(|_| ()) }).await?;
        Ok(())
    }

    /// "Who's watching": the users signed in on a server from this device.
    pub async fn profiles(
        &self,
        endpoint_id: String,
    ) -> Result<Vec<Arc<SpoolSession>>, SpoolError> {
        let client = self.client.clone();
        let profiles =
            run(async move { client.profiles(&sdk::parse_server_key(&endpoint_id)?).await })
                .await?;
        Ok(profiles.into_iter().map(session).collect())
    }

    /// The users this device is trusted for on a server: Who's watching
    /// lists them beside `profiles`, matched by username, once their
    /// sessions have ended. The one with `auto_login` opens at start.
    pub async fn trusted_profiles(
        &self,
        endpoint_id: String,
    ) -> Result<Vec<TrustedProfile>, SpoolError> {
        let client = self.client.clone();
        Ok(run(async move {
            client
                .trusted_profiles(&sdk::parse_server_key(&endpoint_id)?)
                .await
        })
        .await?)
    }

    /// Open a trusted profile again without a password, kept like a
    /// sign-in. `SignInRequired` once the device isn't trusted for them
    /// any more: they sign in in full.
    pub async fn resume_profile(
        &self,
        endpoint_id: String,
        user_id: String,
    ) -> Result<Arc<SpoolSession>, SpoolError> {
        let client = self.client.clone();
        let resumed = run(async move {
            client
                .resume_profile(&sdk::parse_server_key(&endpoint_id)?, &user_id.into())
                .await
        })
        .await?;
        Ok(session(resumed))
    }

    /// Redeem a guest invite as portable identity `identity` (hex): the
    /// server grants it access, makes no account; this device's
    /// credential for it signs in. Saves and pins the server.
    /// `already_granted` says the identity had access there already, and
    /// the invite kept its use.
    pub async fn redeem_invite_portable(
        &self,
        link: String,
        identity: String,
        display_name: Option<String>,
    ) -> Result<PortableInviteRedeemed, SpoolError> {
        let identity = crate::portable::identity(&identity)?;
        let client = self.client.clone();
        let redeemed = run(async move {
            client
                .redeem_invite_portable(&link, identity, display_name.as_deref())
                .await
        })
        .await?;
        Ok(PortableInviteRedeemed {
            session: session(redeemed.session),
            already_granted: redeemed.already_granted,
        })
    }

    /// Sign in to `endpoint_id` as portable identity `identity` (hex) with
    /// this device's credential for it: no password. The account it's
    /// tied to there, else the identity as a guest.
    pub async fn sign_in_portable(
        &self,
        endpoint_id: String,
        identity: String,
    ) -> Result<Arc<SpoolSession>, SpoolError> {
        let identity = crate::portable::identity(&identity)?;
        let client = self.client.clone();
        let signed_in = run(async move {
            client
                .sign_in_portable(&sdk::parse_server_key(&endpoint_id)?, identity)
                .await
        })
        .await?;
        Ok(session(signed_in))
    }

    /// The profiles on `endpoint_id` that last signed in as a portable
    /// identity: "Who's watching" signs them in again with
    /// `sign_in_portable`, asking nothing.
    pub async fn portable_profiles(
        &self,
        endpoint_id: String,
    ) -> Result<Vec<PortableProfile>, SpoolError> {
        let client = self.client.clone();
        let saved = run(async move {
            client
                .saved_profiles(&sdk::parse_server_key(&endpoint_id)?)
                .await
        })
        .await?;
        Ok(saved
            .into_iter()
            .filter(|p| p.method == Some(sdk::SignInMethod::Portable))
            .filter_map(|p| {
                p.portable.map(|id| {
                    let (identity, identity_fingerprint) = identity_strings(id);
                    PortableProfile {
                        username: p.username,
                        display_name: p.display_name,
                        identity,
                        identity_fingerprint,
                    }
                })
            })
            .collect())
    }

    /// Every profile kept on this device for `endpoint_id`: who else a
    /// Leave leaves the server here for, and, offline, whose session has
    /// ended and how each signs in again.
    pub async fn saved_profiles(
        &self,
        endpoint_id: String,
    ) -> Result<Vec<SavedProfileName>, SpoolError> {
        let client = self.client.clone();
        let saved = run(async move {
            client
                .saved_profiles(&sdk::parse_server_key(&endpoint_id)?)
                .await
        })
        .await?;
        Ok(saved.into_iter().map(SavedProfileName::from).collect())
    }

    /// What an invite link says, sending nothing: the server, its
    /// fingerprint, its kind (account, guest, or a server's federation
    /// invite), the hints. `NotAnInvite` for a paste that isn't one.
    pub async fn read_invite(&self, link: String) -> Result<InviteInfo, SpoolError> {
        let client = self.client.clone();
        Ok(run(async move { client.read_invite(&link).await }).await?)
    }

    /// Reach the invite's server (Hello only, nothing saved), for "Is this
    /// the server you were invited to?": its name, fingerprint, server id.
    pub async fn connect_invite(&self, link: String) -> Result<ServerEntry, SpoolError> {
        let client = self.client.clone();
        Ok(run(async move { client.connect_invite(&link).await }).await?)
    }

    /// "Got an invite?": reach the server `link` names and ask what its
    /// code is (valid, expired, used, revoked, no match), using nothing up
    /// and saving nothing. Each lookup counts toward the server's five
    /// wrong guesses; after them, `RateLimited`. `NotOnServer` when the
    /// server can't look invites up: show the join as before.
    pub async fn look_up_invite(&self, link: String) -> Result<InviteLookup, SpoolError> {
        let client = self.client.clone();
        Ok(run(async move { client.look_up_invite(&link).await }).await?)
    }

    /// A code typed in (`QW7K-2MFP-XR4T`, any case or dashes), looked up
    /// at server `endpoint_id`: a saved one (`addrs` empty), or one heard
    /// on the network or reached at `addrs` ("host:port").
    /// `NotAnInviteCode` before anything is sent; otherwise as
    /// `look_up_invite`.
    pub async fn look_up_invite_code(
        &self,
        endpoint_id: String,
        addrs: Vec<String>,
        typed: String,
    ) -> Result<InviteLookup, SpoolError> {
        let addrs = self::addrs(&addrs)?;
        let client = self.client.clone();
        Ok(run(async move {
            client
                .look_up_invite_code(&sdk::parse_server_key(&endpoint_id)?, addrs, &typed)
                .await
        })
        .await?)
    }

    /// Add a server by the address typed (`sf.example.org`): fetch its
    /// document over HTTPS and say its key, fingerprint and name. Nothing
    /// is saved or dialled; go on with `connect(endpoint_id)`, show the
    /// fingerprint, then `pin(endpoint_id, verified)`. The key came from
    /// the address typed, so the fingerprint is to be checked against the
    /// server's web UI before saying verified. Errors: `InvalidInput`
    /// (not an address), `NotHttps`, `ServerLookupFailed` with its
    /// `reason` (`NameNotFound`: "Can't find <address>"; `NoAnswer`,
    /// `TimedOut`: "No answer"; `Tls`), `NotASpoolframeServer` (it
    /// answered, but not as a Spoolframe server), `MalformedServerDocument`, and
    /// `IdentityChanged` when a saved server looked up at this address
    /// now has another key (`trust_new_identity(saved, now)` approves it).
    pub async fn look_up_server(&self, address: String) -> Result<ServerLookup, SpoolError> {
        let client = self.client.clone();
        Ok(run(async move { client.look_up_server(&address).await }).await?)
    }

    /// Add a server by a domain whose operator published a
    /// `_spoolframe.<domain>` TXT record: say its key, fingerprint and the
    /// pkarr server the record names. Nothing is saved or dialled; go on
    /// with `connect(endpoint_id)`, show the fingerprint, then
    /// `pin(endpoint_id, verified)`, which keeps the domain. Errors:
    /// `InvalidInput` (not a domain: an address with a scheme or path, an
    /// IP address, an invite link or a key, each saying what to do
    /// instead), `DomainLookupFailed` with its `reason` (`NoRecord`,
    /// `Several`, `Malformed`, `NoAnswer`), and `IdentityChanged` when a
    /// saved server looked up at this domain now has another key
    /// (`trust_new_identity(saved, now)` approves it).
    pub async fn look_up_domain(&self, domain: String) -> Result<DomainLookup, SpoolError> {
        let client = self.client.clone();
        Ok(run(async move { client.look_up_domain(&domain).await }).await?)
    }

    /// The servers heard on this network just now, saved or not, in
    /// `servers()`'s order. `watch_servers` says when to ask again.
    pub async fn lan_servers(&self) -> Result<Vec<ServerEntry>, SpoolError> {
        let client = self.client.clone();
        Ok(run(async move { client.lan_servers().await }).await?)
    }

    /// What server `endpoint_id`, from `lan_servers`, says of itself
    /// before anyone signs in: its version, and whether it's invite only.
    /// Only `Hello` is sent; nothing is saved.
    pub async fn lan_server_info(&self, endpoint_id: String) -> Result<LanServerInfo, SpoolError> {
        let client = self.client.clone();
        Ok(run(async move {
            client
                .lan_server_info(&sdk::parse_server_key(&endpoint_id)?)
                .await
        })
        .await?)
    }

    /// Save the invite's server (pinned, verified by the link) without
    /// making an account: "Save server only", or a link with no code.
    pub async fn save_invite_server(&self, link: String) -> Result<ServerEntry, SpoolError> {
        let client = self.client.clone();
        Ok(run(async move { client.save_invite_server(&link).await }).await?)
    }

    /// Make the invite's account and sign in; the server is saved only if
    /// that works. `UsernameTaken`, `InviteInvalid`, `InviteExpired`,
    /// `InviteExhausted` as the server answers.
    pub async fn redeem_invite(
        &self,
        link: String,
        username: String,
        display_name: Option<String>,
        password: String,
    ) -> Result<Arc<SpoolSession>, SpoolError> {
        let client = self.client.clone();
        let redeemed = run(async move {
            client
                .redeem_invite(&link, &username, display_name.as_deref(), &password)
                .await
        })
        .await?;
        Ok(session(redeemed))
    }

    /// A server's connection state and its changes.
    pub fn state(&self, endpoint_id: String) -> Result<Arc<StateWatch>, SpoolError> {
        let watch = self.client.state(&sdk::parse_server_key(&endpoint_id)?)?;
        Ok(Arc::new(StateWatch {
            current: watch.clone(),
            changes: Arc::new(Mutex::new(watch)),
        }))
    }

    /// Each time the server signs this device out of `endpoint_id` (its
    /// last session ended: a sign-out, a revoke, a password change), with
    /// every stored session for it already ended.
    pub fn signed_out(&self, endpoint_id: String) -> Result<Arc<SignOutWatch>, SpoolError> {
        let watch = self
            .client
            .signed_out(&sdk::parse_server_key(&endpoint_id)?)?;
        Ok(Arc::new(SignOutWatch(Arc::new(Mutex::new(watch)))))
    }

    /// Ask to be signed in from another device: a code to show, as text
    /// and as a QR code, while `wait` collects the session. `remember`
    /// asks to be trusted; the approver decides.
    pub async fn begin_device_sign_in(
        &self,
        endpoint_id: String,
        remember: bool,
    ) -> Result<Arc<PendingSignIn>, SpoolError> {
        let client = self.client.clone();
        let sign_in = run(async move {
            client
                .begin_device_sign_in(&sdk::parse_server_key(&endpoint_id)?, remember)
                .await
        })
        .await?;
        Ok(Arc::new(PendingSignIn {
            client: self.client.clone(),
            sign_in,
            cancelled: std::sync::Mutex::new(tokio::sync::watch::channel(false).0),
        }))
    }

    /// The app is back in the foreground (or the device woke, or changed
    /// network): each open connection is pinged, and one that died while
    /// suspended is redialled, so the next request doesn't wait it out.
    /// Cheap; returns within a couple of seconds.
    pub async fn resume(&self) {
        let client = self.client.clone();
        run(async move { client.resume().await }).await
    }

    /// Close every connection. The client is done after this.
    pub async fn close(&self) {
        let client = self.client.clone();
        run(async move { client.close().await }).await
    }
}

/// The server list, as it changes.
#[derive(uniffi::Object)]
pub struct ServerWatch {
    /// Weak: the watch must not keep the client, and so its list's
    /// sender, alive, or `next` never ends.
    client: sdk::WeakClient,
    changes: Arc<Mutex<sdk::ServersWatch>>,
}

#[uniffi::export]
impl ServerWatch {
    /// `servers()` after the next change; `None` once the client is
    /// gone.
    pub async fn next(&self) -> Result<Option<Vec<ServerEntry>>, SpoolError> {
        let client = self.client.clone();
        let changes = self.changes.clone();
        run(async move {
            if !changes.lock().await.changed().await {
                return Ok(None);
            }
            match client.upgrade() {
                Some(client) => client.servers().await.map(Some),
                None => Ok(None),
            }
        })
        .await
        .map_err(Into::into)
    }
}

/// One server's connection banner: its state, sign-outs and a needed
/// update.
#[derive(uniffi::Object)]
pub struct ServerEventWatch {
    current: ConnectionState,
    events: Arc<Mutex<sdk::ServerEvents>>,
}

#[uniffi::export]
impl ServerEventWatch {
    /// The connection state when the watch began.
    pub fn current(&self) -> ConnectionState {
        self.current
    }

    /// The next event; `None` once the client is gone.
    pub async fn next(&self) -> Option<ServerEvent> {
        let events = self.events.clone();
        run(async move { events.lock().await.next().await }).await
    }
}

/// Changes of one server's connection state.
#[derive(uniffi::Object)]
pub struct StateWatch {
    current: sdk::StateWatch,
    changes: Arc<Mutex<sdk::StateWatch>>,
}

#[uniffi::export]
impl StateWatch {
    pub fn current(&self) -> ConnectionState {
        self.current.current()
    }

    /// Why the link stopped dialling, while Disconnected: something
    /// dialling again won't fix (the app is too old, the server isn't the
    /// pinned one, this device was signed out). `None` while it's still
    /// trying.
    pub fn stopped(&self) -> Option<SpoolError> {
        self.current.stopped().map(Into::into)
    }

    /// The next state; `None` once the client is gone.
    pub async fn changed(&self) -> Option<ConnectionState> {
        let watch = self.changes.clone();
        run(async move { watch.lock().await.changed().await }).await
    }
}

/// The server signing this device out, as it happens.
#[derive(uniffi::Object)]
pub struct SignOutWatch(Arc<Mutex<sdk::SignOutWatch>>);

#[uniffi::export]
impl SignOutWatch {
    /// Waits for the next sign-out; `false` once the client is gone. One
    /// between two calls returns at once.
    pub async fn next(&self) -> bool {
        let watch = self.0.clone();
        run(async move { watch.lock().await.next().await })
            .await
            .is_some()
    }
}

/// What a waiting sign-in shows ([`PendingSignIn::details`]).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SignInCode {
    /// As shown, large: `BCDF-GHJK`.
    pub code: String,
    /// What the QR code carries.
    pub link: String,
    /// The server's web page that approves it; `None` without a public
    /// web UI.
    pub web_url: Option<String>,
    /// How long it can be approved from when it began.
    pub expires_in: std::time::Duration,
}

/// This device's sign-in, waiting for another device to approve it.
#[derive(uniffi::Object)]
pub struct PendingSignIn {
    client: sdk::Client,
    sign_in: sdk::DeviceSignIn,
    /// Set by `cancel` for every `wait` under way, then replaced: a wait
    /// begun after a cancel is not stopped by it, as in 0.21.1. A
    /// foreign task's cancellation doesn't reach a Rust future.
    cancelled: std::sync::Mutex<tokio::sync::watch::Sender<bool>>,
}

#[uniffi::export]
impl PendingSignIn {
    /// The code as shown, large: `BCDF-GHJK`.
    pub fn code(&self) -> String {
        self.sign_in.display_code.clone()
    }

    /// What the QR code carries: `spoolframe://approve?server=…&code=…`.
    pub fn link(&self) -> String {
        self.sign_in.link.clone()
    }

    /// The server's web page that approves it, for any phone's camera;
    /// `None` when the server's web UI has no public URL.
    pub fn web_url(&self) -> Option<String> {
        self.sign_in.web_url.clone()
    }

    /// How long it can be approved from when it began (5 minutes).
    pub fn expires_in(&self) -> std::time::Duration {
        self.sign_in.expires_in
    }

    /// The code, link, web page and expiry in one record, as the screen
    /// shows them.
    pub fn details(&self) -> SignInCode {
        SignInCode {
            code: self.code(),
            link: self.link(),
            web_url: self.web_url(),
            expires_in: self.expires_in(),
        }
    }

    /// Wait for the outcome: the session once approved, `SignInDenied`, or
    /// `SignInExpired` (start again). `Cancelled` once `cancel` stops it.
    /// Dropped, the wait stops, and collects nothing.
    pub async fn wait(&self) -> Result<Arc<SpoolSession>, SpoolError> {
        let client = self.client.clone();
        let sign_in = self.sign_in.clone();
        let cancelled = self.cancelled.lock().expect("never poisoned").subscribe();
        let approved = run(async move {
            // `run` ends this when the wait is dropped: the wait for the
            // approval stops, and a session being kept is kept whole,
            // then signed out, as one cancelled is.
            client
                .await_device_sign_in_unless(&sign_in, cancelled)
                .await?
                .ok_or(SpoolError::Cancelled)
        })
        .await?;
        Ok(session(approved))
    }

    /// Stop waiting: every `wait` under way ends with `Cancelled`, and
    /// nothing it would have signed in is kept. With none under way it
    /// does nothing: a `wait` begun after it waits as usual. The code
    /// lapses on the server unless waited for again.
    pub fn cancel(&self) {
        let mut waits = self.cancelled.lock().expect("never poisoned");
        // Those under way read it as they end, the sender gone or not.
        waits.send_replace(true);
        *waits = tokio::sync::watch::channel(false).0;
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {
    use super::*;
    use crate::storage::{SecretCipher, StorageFailure};
    use crate::values::DeviceCapabilities;

    fn device(catalog_cache: Option<u32>) -> DeviceSpec {
        DeviceSpec {
            name: "iPhone".into(),
            client_name: "spoolframe-ios".into(),
            client_version: "1".into(),
            platform: Platform::Ios,
            capabilities: DeviceCapabilities::default(),
            relays: true,
            experimental: Experimental::default(),
            downloads_dir: None,
            catalog_cache,
            language: None,
            meta_libraries: false,
        }
    }

    struct PlainCipher;

    impl SecretCipher for PlainCipher {
        fn seal(&self, _name: String, plain: Vec<u8>) -> Result<Vec<u8>, StorageFailure> {
            Ok(plain)
        }

        fn unseal(&self, _name: String, sealed: Vec<u8>) -> Result<Vec<u8>, StorageFailure> {
            Ok(sealed)
        }
    }

    /// `open_files` reads the device key through the storage it was given:
    /// a second start is the same device.
    #[tokio::test]
    async fn opening_on_file_storage_keeps_the_device() {
        let dir =
            std::env::temp_dir().join(format!("spoolframe-ffi-open-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.display().to_string();
        let storage = || FileStorage::new(root.clone(), Arc::new(PlainCipher)).unwrap();

        let first = SpoolClient::open_files(storage(), device(None), None)
            .await
            .unwrap();
        let second = SpoolClient::open_files(storage(), device(None), None)
            .await
            .unwrap();

        assert_eq!(first.id(), second.id());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A client on fresh file storage under the temporary directory
    /// `name`, made off the async threads, and that directory.
    async fn on_files(name: &str) -> (std::path::PathBuf, Arc<SpoolClient>) {
        let dir = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        let root = dir.clone();
        let storage = tokio::task::spawn_blocking(move || {
            let _ = std::fs::remove_dir_all(&root);
            FileStorage::new(root.display().to_string(), Arc::new(PlainCipher)).unwrap()
        })
        .await
        .unwrap();
        let client = SpoolClient::open_files(storage, device(None), None)
            .await
            .unwrap();
        (dir, client)
    }

    /// Kotlin and Swift still pass a server's key as text: what is not a
    /// key is `UnknownServer`, naming the text, as before the SDK took a
    /// typed key.
    #[tokio::test]
    async fn text_that_is_not_a_server_key_is_an_unknown_server() {
        let (dir, client) = on_files("spoolframe-ffi-bad-key").await;

        let refused = client.connect("not a key".into()).await.unwrap_err();

        tokio::fs::remove_dir_all(&dir).await.unwrap();
        assert!(
            matches!(&refused, SpoolError::UnknownServer { server } if server.contains("\"not a key\"")),
            "{refused:?}"
        );
    }

    /// A download profile is set for a server's key only: other text is
    /// `UnknownServer`, as the calls that dial say it.
    #[tokio::test]
    async fn a_download_profile_of_text_that_is_not_a_key_is_an_unknown_server() {
        let (dir, client) = on_files("spoolframe-ffi-bad-profile-key").await;

        let refused = client
            .set_download_profile("not a key".into(), "local:1".into())
            .unwrap_err();

        tokio::fs::remove_dir_all(&dir).await.unwrap();
        assert!(
            matches!(&refused, SpoolError::UnknownServer { .. }),
            "{refused:?}"
        );
    }

    /// The app turns the catalog cache on with a capacity; off by default.
    #[test]
    fn a_device_says_its_language() {
        let spec = DeviceSpec {
            language: Some("en-US".into()),
            ..device(None)
        };
        assert_eq!(options_of(&spec, None).language.as_deref(), Some("en-US"));
    }

    struct NoSpan;

    impl TraceContextSource for NoSpan {
        fn current_traceparent(&self) -> Option<String> {
            None
        }
    }

    /// The trace source given to `open` is the SDK's: each request asks
    /// it. With none (the default), the SDK sends no trace.
    #[test]
    fn a_trace_source_given_to_open_is_the_sdks() {
        let source: Arc<dyn TraceContextSource> = Arc::new(NoSpan);
        assert!(options_of(&device(None), Some(source)).trace.is_some());
        assert!(options_of(&device(None), None).trace.is_none());
    }

    /// P9-12: the meta libraries are named only when the app opts in;
    /// every other feature the SDK knows is named either way.
    #[test]
    fn a_device_names_the_meta_libraries_only_when_it_opts_in() {
        let opted = DeviceSpec {
            meta_libraries: true,
            ..device(None)
        };
        let default = options_of(&device(None), None).features;
        assert!(!default.contains(sdk::Feature::MetaLibraries));
        assert_eq!(
            options_of(&opted, None).features,
            default | sdk::Feature::MetaLibraries
        );
        assert_eq!(default, sdk::Features::all() - sdk::Feature::MetaLibraries);
    }

    #[test]
    fn a_device_asks_for_the_catalog_cache_by_its_capacity() {
        assert_eq!(
            [
                options_of(&device(Some(500)), None).catalog_cache,
                options_of(&device(None), None).catalog_cache,
            ],
            [Some(sdk::CacheConfig { capacity: 500 }), None]
        );
    }

    fn saved(sign_in: sdk::ProfileSignIn, method: sdk::SignInMethod) -> sdk::SavedProfile {
        sdk::SavedProfile {
            username: "alice".into(),
            display_name: "Alice".into(),
            sign_in,
            method: Some(method),
            portable: None,
            admin: false,
        }
    }

    /// sf-android's "Sign in to Nimble again", offline: a profile whose
    /// session the server ended says so, and how it signed in last.
    #[test]
    fn a_profile_whose_session_ended_says_so_with_its_method() {
        let name = SavedProfileName::from(saved(
            sdk::ProfileSignIn::Password,
            sdk::SignInMethod::Passkey,
        ));
        assert!(name.session_ended);
        assert_eq!(name.method, Some(sdk::SignInMethod::Passkey));
        assert_eq!(name.portable, None);
        assert_eq!(name.portable_fingerprint, None);
    }

    #[test]
    fn a_profile_with_a_session_kept_has_not_ended() {
        let name = SavedProfileName::from(saved(
            sdk::ProfileSignIn::Automatic,
            sdk::SignInMethod::Password,
        ));
        assert!(!name.session_ended);
        assert_eq!(name.method, Some(sdk::SignInMethod::Password));
    }

    /// A portable profile carries its identity as `PortableProfile`
    /// does, for `sign_in_portable` with no password sheet.
    #[test]
    fn a_portable_profile_carries_its_identity() {
        let id: spoolframe_protocol::portable::PortableUserId =
            "610b431103deb4f932b5a063abf7d0f5d3fdcb63a6ae542283d6d4e0fd737111"
                .parse()
                .unwrap();
        let mut profile = saved(sdk::ProfileSignIn::Password, sdk::SignInMethod::Portable);
        profile.portable = Some(id);
        let name = SavedProfileName::from(profile);
        assert!(name.session_ended);
        assert_eq!(name.portable, Some(id.to_string()));
        assert_eq!(name.portable_fingerprint, Some(id.fingerprint()));
    }
}
