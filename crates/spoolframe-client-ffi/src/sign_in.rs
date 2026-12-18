//! Profiles and signing in, as the SDK decides them: "Who's watching" and
//! where the app opens, the PIN and password rules, links, invites by
//! code, confirming it's you, WebAuthn's JSON, each profile's saved
//! values, and an identity's overview.

use std::sync::Arc;

use spoolframe_client_sdk::{
    self as sdk, AddressClass, AppLink, DeviceAddress, ErrorKind, FinishPasskeyRegistration,
    FinishPasskeySignIn, InviteInfo, InviteLookup, InviteNext, InviteRefusal, LastProfile,
    LaunchTarget, PasskeyCreation, PasskeyRequest, PasswordProblem, PinFailure, PinRefusal,
    RootLocation, SignInMethod,
};

use crate::client::SpoolClient;
use crate::error::SpoolError;
use crate::portable::{IssuedDevice, PortableIdentity, SpoolPortable, identity};
use crate::runtime::run;
use crate::security_key::{IdentityRoot, root_of};
use crate::session::SpoolSession;

/// How a profile on "Who's watching" opens.
#[derive(uniffi::Enum)]
pub enum ProfileOpens {
    /// Signed in now: open this session.
    Session { session: Arc<SpoolSession> },
    /// `resume_profile` with `user_id`, no password.
    Trusted { user_id: String },
    /// `sign_in_portable` with `identity` (hex), nothing asked.
    Portable { identity: String },
    /// Sign in again, the way they last did.
    SignIn { method: Option<SignInMethod> },
}

/// One profile on "Who's watching".
#[derive(uniffi::Record)]
pub struct WatchingProfile {
    pub username: String,
    pub display_name: String,
    pub opens: ProfileOpens,
    pub locked: bool,
    /// It has a PIN, locked now or not: a lock on its card. False for a
    /// saved sign-in with no session, where nothing here says.
    pub pin_required: bool,
    /// How many digits its PIN has, when the server says.
    pub pin_digits: Option<u8>,
    pub auto_login: bool,
    pub last: bool,
    /// The server's admin: an "Admin" label, whose PIN turns on what
    /// only an admin may.
    pub admin: bool,
}

/// "Who's watching" on one server, and where the app goes.
#[derive(uniffi::Record)]
pub struct WhosWatching {
    pub profiles: Vec<WatchingProfile>,
    /// For `open_last` as asked.
    pub launch: LaunchTarget,
    /// The server wasn't reached: these are the sign-ins saved here, none
    /// opens until it's back; offline mode shows their downloads.
    pub offline: bool,
}

/// A server a paired guest, or a TV a phone signs in, could not be
/// signed in to.
#[derive(Debug, Clone, uniffi::Record)]
pub struct ServerFailure {
    pub server: String,
    pub kind: ErrorKind,
    /// Why, typed: "Try again in a few minutes", "Couldn't reach the
    /// server", and so on.
    pub reason: crate::phone_sign_in::SignInFailure,
    pub message: String,
}

impl ServerFailure {
    /// `server` (hex) was not signed in to, for `error`.
    pub(crate) fn new(server: String, error: sdk::SdkError) -> Self {
        let (reason, _) = crate::phone_sign_in::SignInFailure::of(&sdk::SignInFailure::of(&error));
        let error = SpoolError::from(error);
        Self {
            server,
            kind: error.kind(),
            reason,
            message: error.to_string(),
        }
    }
}

/// What `sign_in_paired` did, and what a phone signed a TV in to
/// (`SpoolHeldSignIn.confirm`).
#[derive(uniffi::Record)]
pub struct PairedSignIn {
    /// In order: open the first.
    pub sessions: Vec<Arc<SpoolSession>>,
    pub failed: Vec<ServerFailure>,
}

impl PairedSignIn {
    pub(crate) fn new(
        sessions: Vec<sdk::Session>,
        failed: Vec<(Option<sdk::EndpointKey>, sdk::SdkError)>,
    ) -> Self {
        Self {
            sessions: sessions
                .into_iter()
                .map(|s| Arc::new(SpoolSession::new(s)))
                .collect(),
            failed: failed
                .into_iter()
                .map(|(server, error)| ServerFailure::new(key_text(server), error))
                .collect(),
        }
    }
}

/// One server's sign-in, done.
#[derive(uniffi::Enum)]
pub enum ServerSignIn {
    SignedIn {
        server: String,
        session: Arc<SpoolSession>,
    },
    Failed {
        failure: ServerFailure,
    },
}

/// A server's key as the apps see it: hex, or empty for a phone's offer
/// of text that was not a key.
fn key_text(key: Option<sdk::EndpointKey>) -> String {
    key.map(|k| k.to_string()).unwrap_or_default()
}

/// The apps' server keys, each read as one: `UnknownServer` for the first
/// that is not.
fn server_keys(servers: &[String]) -> Result<Vec<sdk::EndpointKey>, SpoolError> {
    Ok(servers
        .iter()
        .map(|s| sdk::parse_server_key(s))
        .collect::<Result<_, _>>()?)
}

impl From<sdk::ServerSignIn> for ServerSignIn {
    fn from(done: sdk::ServerSignIn) -> Self {
        match done.result {
            Ok(session) => Self::SignedIn {
                server: key_text(done.server),
                session: Arc::new(SpoolSession::new(session)),
            },
            Err(error) => Self::Failed {
                failure: ServerFailure::new(key_text(done.server), error),
            },
        }
    }
}

/// Each server's sign-in as it finishes: `next()` until none.
#[derive(uniffi::Object)]
pub struct ServerSignInWatch {
    /// What `next` reads, one at a time.
    reading: Arc<tokio::sync::Mutex<sdk::ServerSignIns>>,
    /// A copy that only reads the total: never behind a pending `next`.
    totals: sdk::ServerSignIns,
}

impl ServerSignInWatch {
    pub(crate) fn new(sign_ins: sdk::ServerSignIns) -> Arc<Self> {
        Arc::new(Self {
            totals: sign_ins.clone(),
            reading: Arc::new(tokio::sync::Mutex::new(sign_ins)),
        })
    }
}

#[uniffi::export]
impl ServerSignInWatch {
    /// How many servers in all; none until known. Answers at once, even
    /// while a `next` waits.
    pub async fn total(&self) -> Option<u32> {
        self.totals
            .total()
            .map(|t| u32::try_from(t).unwrap_or(u32::MAX))
    }

    /// The next server done; none once all have been given.
    pub async fn next(&self) -> Option<ServerSignIn> {
        let watch = self.reading.clone();
        run(async move { watch.lock().await.next().await })
            .await
            .map(Into::into)
    }
}

/// How "Confirm it's you" confirms the user.
#[derive(Debug, Clone, uniffi::Enum)]
pub enum Reauth {
    /// Sign `request` with an app passkey, then `finish_confirm_passkey`.
    Passkey { request: PasskeyRequest },
    /// No app passkey: `confirm_password`.
    Password,
}

#[uniffi::export]
impl SpoolClient {
    /// "Who's watching" on `endpoint_id`, merged, with where to go: at
    /// start (`open_last`), or when the user went back to pick.
    pub async fn whos_watching(
        &self,
        endpoint_id: String,
        open_last: bool,
    ) -> Result<WhosWatching, SpoolError> {
        let client = self.client.clone();
        let watching = run(async move {
            client
                .whos_watching(&sdk::parse_server_key(&endpoint_id)?)
                .await
        })
        .await?;
        let launch = watching.launch_target(open_last);
        Ok(WhosWatching {
            launch,
            offline: watching.offline,
            profiles: watching
                .profiles
                .into_iter()
                .map(|p| WatchingProfile {
                    username: p.username,
                    display_name: p.display_name,
                    opens: match p.opens {
                        sdk::ProfileOpens::Session(s) => ProfileOpens::Session {
                            session: Arc::new(SpoolSession::new(s)),
                        },
                        sdk::ProfileOpens::Trusted { user_id } => ProfileOpens::Trusted {
                            user_id: user_id.into_string(),
                        },
                        sdk::ProfileOpens::Portable { identity } => ProfileOpens::Portable {
                            identity: identity.to_string(),
                        },
                        sdk::ProfileOpens::SignIn { method } => ProfileOpens::SignIn { method },
                    },
                    locked: p.locked,
                    pin_required: p.pin_required,
                    pin_digits: p.pin_digits,
                    auto_login: p.auto_login,
                    last: p.last,
                    admin: p.admin,
                })
                .collect(),
        })
    }

    /// Open `username`'s profile on `endpoint_id`, as "Who's watching"
    /// lists it, as the foreground profile: no walk over `profiles`,
    /// `trusted_profiles` and `resume_profile`. A locked one opens too;
    /// `unlock` it with its PIN before anything else. `NotFound` for no
    /// such profile, `SignInRequired` for one that signs in again,
    /// `Unreachable` with the server not reached.
    pub async fn open_profile(
        &self,
        endpoint_id: String,
        username: String,
    ) -> Result<Arc<SpoolSession>, SpoolError> {
        let client = self.client.clone();
        let session = run(async move {
            client
                .open_profile(&sdk::parse_server_key(&endpoint_id)?, &username)
                .await
        })
        .await?;
        Ok(Arc::new(SpoolSession::new(session)))
    }

    /// Take `username` off "Who's watching" for `endpoint_id` on this
    /// device. A session kept for them is only forgotten here, not ended
    /// on the server: `sign_out` does both.
    pub async fn forget_profile(
        &self,
        endpoint_id: String,
        username: String,
    ) -> Result<(), SpoolError> {
        let client = self.client.clone();
        Ok(run(async move {
            client
                .forget_profile(&sdk::parse_server_key(&endpoint_id)?, &username)
                .await
        })
        .await?)
    }

    /// Keep `username` on `endpoint_id` as the profile browsed last.
    pub async fn remember_last(
        &self,
        endpoint_id: String,
        username: String,
    ) -> Result<(), SpoolError> {
        let client = self.client.clone();
        Ok(run(async move {
            client
                .remember_last(&sdk::parse_server_key(&endpoint_id)?, &username)
                .await
        })
        .await?)
    }

    /// The profile browsed last, on any server.
    pub async fn last_profile(&self) -> Result<Option<LastProfile>, SpoolError> {
        let client = self.client.clone();
        Ok(run(async move { client.last_profile().await }).await?)
    }

    /// Forget the last profile, if it is `username` on `endpoint_id`.
    pub async fn forget_last(
        &self,
        endpoint_id: String,
        username: String,
    ) -> Result<(), SpoolError> {
        let client = self.client.clone();
        Ok(run(async move {
            client
                .forget_last(&sdk::parse_server_key(&endpoint_id)?, &username)
                .await
        })
        .await?)
    }

    /// Sign in as `identity` (hex) on each of `servers`; one failing never
    /// stops the rest.
    pub async fn sign_in_paired(
        &self,
        identity: String,
        servers: Vec<String>,
    ) -> Result<PairedSignIn, SpoolError> {
        let identity = crate::portable::identity(&identity)?;
        let servers = server_keys(&servers)?;
        let client = self.client.clone();
        let signed = run(async move {
            Ok::<_, sdk::SdkError>(client.sign_in_paired(identity, &servers).await)
        })
        .await?;
        Ok(PairedSignIn::new(signed.sessions, signed.failed))
    }

    /// `sign_in_paired`, each server's result as it finishes; all at
    /// once, going on whether or not it is read.
    pub async fn sign_in_paired_progress(
        &self,
        identity: String,
        servers: Vec<String>,
    ) -> Result<Arc<ServerSignInWatch>, SpoolError> {
        let identity = crate::portable::identity(&identity)?;
        let servers = server_keys(&servers)?;
        let client = self.client.clone();
        // Started on the core's runtime, where its task runs.
        let sign_ins = run(async move { client.sign_in_paired_progress(identity, servers) }).await;
        Ok(ServerSignInWatch::new(sign_ins))
    }

    /// Join `endpoint_id` with a code typed in: looked up, then redeemed.
    pub async fn redeem_invite_code(
        &self,
        endpoint_id: String,
        addrs: Vec<String>,
        typed: String,
        username: String,
        display_name: Option<String>,
        password: String,
    ) -> Result<Arc<SpoolSession>, SpoolError> {
        let addrs = crate::client::addrs(&addrs)?;
        let client = self.client.clone();
        let session = run(async move {
            client
                .redeem_invite_code(
                    &sdk::parse_server_key(&endpoint_id)?,
                    addrs,
                    &typed,
                    &username,
                    display_name.as_deref(),
                    &password,
                )
                .await
        })
        .await?;
        Ok(Arc::new(SpoolSession::new(session)))
    }

    /// What the app keeps for `username` on `endpoint_id`, under the hash
    /// of `endpoint_id` as the app spells it.
    pub fn profile_values(&self, endpoint_id: String, username: String) -> Arc<ProfileValues> {
        Arc::new(ProfileValues(
            self.client
                .profile_store_as_spelled(&endpoint_id, &username),
        ))
    }
}

#[uniffi::export]
impl SpoolSession {
    /// Unlock with the PIN that opened this profile's downloads offline;
    /// `false` with none held.
    pub async fn unlock_as_offline(&self) -> Result<bool, SpoolError> {
        self.call(|s| async move { s.unlock_as_offline().await })
            .await
    }

    /// That PIN is held: no PIN pad needed.
    pub fn unlocked_offline(&self) -> bool {
        self.session.unlocked_offline()
    }

    /// How "Confirm it's you" confirms this user.
    pub async fn reauth_options(&self) -> Result<Reauth, SpoolError> {
        let reauth = self
            .call(|s| async move { s.reauth_options().await })
            .await?;
        Ok(match reauth {
            sdk::Reauth::Passkey { request } => Reauth::Passkey { request },
            sdk::Reauth::Password => Reauth::Password,
        })
    }

    /// The portable identity this user is (hex); none for an account.
    pub fn portable_identity(&self) -> Option<String> {
        self.session.user().portable_id().map(|id| id.to_string())
    }
}

/// What the app keeps for one profile, by name: lowercase letters,
/// digits, `-` and `_`.
#[derive(uniffi::Object)]
pub struct ProfileValues(sdk::ProfileStore);

#[uniffi::export]
impl ProfileValues {
    pub async fn get(&self, name: String) -> Result<Option<Vec<u8>>, SpoolError> {
        let store = self.0.clone();
        Ok(run(async move { store.get(&name).await }).await?)
    }

    /// `None` removes it.
    pub async fn set(&self, name: String, value: Option<Vec<u8>>) -> Result<(), SpoolError> {
        let store = self.0.clone();
        Ok(run(async move { store.set(&name, value).await }).await?)
    }
}

#[uniffi::export]
impl SpoolError {
    /// What a PIN pad says after this error from a PIN's check; none for
    /// one that is not about the PIN.
    pub fn pin_failure(&self) -> Option<PinFailure> {
        PinFailure::of(&self.classified()?)
    }

    /// What this error from redeeming an invite says of its code.
    pub fn invite_refusal(&self) -> Option<InviteRefusal> {
        InviteRefusal::of_error(&self.classified()?)
    }
}

/// Why `typed` is no PIN; none when it is one.
#[uniffi::export]
pub fn pin_refusal(typed: String) -> Option<PinRefusal> {
    sdk::Pin::new(&typed).err()
}

/// The fewest and most digits a PIN has: a PIN pad's length.
#[uniffi::export]
pub fn pin_digits_range() -> Vec<u8> {
    vec![sdk::PIN_MIN_DIGITS, sdk::PIN_MAX_DIGITS]
}

/// The fewest characters a new password has.
#[uniffi::export]
pub fn password_min_chars() -> u32 {
    sdk::PASSWORD_MIN
}

/// Why `typed` cannot be a new password; none when it can.
#[uniffi::export]
pub fn password_problem(typed: String) -> Option<PasswordProblem> {
    sdk::password_problem(&typed)
}

/// How an approval shows where a device asked from.
#[uniffi::export]
pub fn address_class(from: DeviceAddress) -> AddressClass {
    sdk::address_class(&from)
}

/// What a link opens; none for no link the app takes.
#[uniffi::export]
pub fn parse_app_link(text: String) -> Option<AppLink> {
    sdk::parse_app_link(&text)
}

#[uniffi::export]
pub fn is_invite_link(text: String) -> bool {
    sdk::is_invite_link(&text)
}

/// The https form of invite `link`, to send as text.
#[uniffi::export]
pub fn invite_share_link(link: String) -> Option<String> {
    sdk::invite_share_link(&link)
}

/// What an invite's check leads to.
#[uniffi::export]
pub fn invite_next(
    info: InviteInfo,
    lookup: Option<InviteLookup>,
    identities_here: bool,
) -> InviteNext {
    sdk::invite_next(&info, lookup.as_ref(), identities_here)
}

/// The hash a profile's values are kept under: the Linux app's, of
/// `server` as the app spells it.
#[uniffi::export]
pub fn profile_hash(server: String, username: String) -> String {
    sdk::profile_hash_as_spelled(&server, &username)
}

/// `request` as WebAuthn's request options JSON.
#[uniffi::export]
pub fn passkey_request_json(request: PasskeyRequest) -> String {
    sdk::webauthn::request_options(&request)
}

/// `creation` as WebAuthn's creation options JSON.
#[uniffi::export]
pub fn passkey_creation_json(creation: PasskeyCreation) -> String {
    sdk::webauthn::creation_options(&creation)
}

/// A platform's JSON answer to a passkey request, to finish with.
#[uniffi::export]
pub fn passkey_assertion_from_json(json: String) -> Result<FinishPasskeySignIn, SpoolError> {
    Ok(sdk::webauthn::assertion(&json)?)
}

/// A platform's JSON answer to a passkey creation, to keep as `name`.
#[uniffi::export]
pub fn passkey_registration_from_json(
    json: String,
    name: String,
) -> Result<FinishPasskeyRegistration, SpoolError> {
    Ok(sdk::webauthn::registration(&json, &name)?)
}

/// A device an identity gave a credential to.
#[derive(Debug, Clone, uniffi::Record)]
pub struct IdentityDevice {
    pub device: IssuedDevice,
    pub this_device: bool,
}

/// What can be done with an identity here.
#[derive(Debug, Clone, Copy, uniffi::Record)]
pub struct IdentityAbilities {
    pub sign: bool,
    pub sync: bool,
    pub join: bool,
}

/// An identity's settings page.
#[derive(Debug, Clone, uniffi::Record)]
pub struct IdentityOverview {
    pub identity: PortableIdentity,
    pub roots: Vec<IdentityRoot>,
    pub devices: Vec<IdentityDevice>,
    pub location: RootLocation,
    /// Unix seconds.
    pub renewal_due: Option<i64>,
    pub abilities: IdentityAbilities,
}

#[uniffi::export]
impl SpoolPortable {
    /// Identity `id`'s settings page, from this device alone.
    pub async fn overview(&self, id: String) -> Result<IdentityOverview, SpoolError> {
        let id = identity(&id)?;
        let portable = self.0.clone();
        let o = run(async move { portable.overview(id).await }).await?;
        Ok(IdentityOverview {
            identity: o.identity.into(),
            roots: o.roots.iter().map(root_of).collect(),
            devices: o
                .devices
                .into_iter()
                .map(|d| IdentityDevice {
                    this_device: d.this_device,
                    device: d.credential.into(),
                })
                .collect(),
            location: o.location,
            renewal_due: o.renewal_due,
            abilities: IdentityAbilities {
                sign: o.abilities.sign,
                sync: o.abilities.sync,
                join: o.abilities.join,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use spoolframe_client_sdk as sdk;

    use super::ServerSignInWatch;

    /// A TV showing its code, which no phone answers: its sign-ins'
    /// `next` waits for good.
    async fn waiting() -> (sdk::Client, sdk::PhoneSignIn) {
        let tv = sdk::Client::open_with_options(
            Arc::new(sdk::MemoryStorage::default()),
            sdk::Device {
                name: "tv".into(),
                client_name: "ffi-sign-in-test".into(),
                client_version: "0".into(),
                platform: sdk::types::Platform::Tvos,
                capabilities: Default::default(),
            },
            sdk::ClientOptions {
                lan_discovery: false,
                relays: false,
                ..sdk::ClientOptions::default()
            },
        )
        .await
        .unwrap();
        let shown = tv.start_phone_sign_in("TV", false).await.unwrap();
        (tv, shown)
    }

    /// `total` answers while a `next` waits, rather than queue behind it.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_total_answers_while_a_next_waits() {
        let (tv, shown) = waiting().await;
        let watch = ServerSignInWatch::new(shown.server_sign_ins());
        let pending = {
            let watch = watch.clone();
            tokio::spawn(async move { watch.next().await })
        };
        // The next has the reader by now.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let total = tokio::time::timeout(Duration::from_secs(2), watch.total())
            .await
            .expect("total waited behind next");
        assert_eq!(total, None);
        assert!(!pending.is_finished());
        pending.abort();
        drop(shown);
        tv.close().await;
    }
}
