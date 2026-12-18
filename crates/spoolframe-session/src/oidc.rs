//! Single sign-on with OpenID Connect (P3-04, ARCHITECTURE §24A).
//!
//! The server is the provider's confidential client: the authorization
//! code flow with PKCE, `state` and `nonce`, the browser sent back to
//! `admin.public_url` + [`CALLBACK`], or to a callback of the provider's
//! own beside it ([`Oidc::own_callback`]). The ID token is checked here with
//! `openidconnect`: its signature against the keys in the provider's
//! discovery document (asymmetric algorithms only, never the client
//! secret), its issuer, its audience, its expiry and its nonce.
//!
//! A confirmation (a recent sign-in proved with the provider) asks the
//! provider to sign the account in again (`prompt=login`, `max_age=0`),
//! and takes only an ID token whose `auth_time` is from since it began
//! (A-15): a sign-in the provider merely remembers proves no one is at
//! the keyboard now.
//!
//! A provider never makes or finds accounts. An identity (issuer and
//! subject) signs in only the local user who linked it from My profile
//! while signed in; email is shown, never matched.
//!
//! Each flow begun is held here, in memory, for [`FLOW_LIFETIME`], under
//! its `state`, and is good once. It is bound to the browser that began
//! it by a random value in a cookie of its own, so a callback carried to
//! another browser (a link sent to someone) does nothing there.

use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use openidconnect::core::{
    CoreAuthDisplay, CoreAuthPrompt, CoreAuthenticationFlow, CoreClaimName, CoreClaimType,
    CoreClient, CoreClientAuthMethod, CoreGrantType, CoreJsonWebKey, CoreJsonWebKeyType,
    CoreJweContentEncryptionAlgorithm, CoreJweKeyManagementAlgorithm, CoreJwsSigningAlgorithm,
    CoreResponseMode, CoreResponseType, CoreSubjectIdentifierType,
};
use openidconnect::{
    AdditionalProviderMetadata, AuthType, AuthorizationCode, ClientId, ClientSecret, CsrfToken,
    DiscoveryError, IssuerUrl, JwsSigningAlgorithm, Nonce, PkceCodeChallenge, PkceCodeVerifier,
    ProviderMetadata, RedirectUrl, RequestTokenError, Scope, TokenResponse,
};
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use uclicious::Uclicious;
use url::Url;

use crate::secrets::Secrets;
use crate::store::users::LocalUserId;

/// Where a provider sends the browser back to, under `admin.public_url`.
pub const CALLBACK: &str = "/auth/oidc/callback";

/// Where a provider with a callback of its own sends the browser back to:
/// [`CALLBACK`], then `/` and the provider's key, its name as
/// [`slug`] makes it. A provider has one while more than
/// one is configured and its discovery document does not say it sends
/// `iss` in its authorization responses
/// (`authorization_response_iss_parameter_supported`); the others, and a
/// provider configured alone, use [`CALLBACK`].
fn own_callback_path(name: &str) -> String {
    format!("{CALLBACK}/{}", slug(name))
}

/// How long a flow waits for its callback: time to sign in at the
/// provider, typing a password and a second factor.
pub const FLOW_LIFETIME: Duration = Duration::from_secs(10 * 60);

/// The most flows held at once. Beginning one needs no session (signing
/// in), so this bounds what strangers can make the server keep.
pub const MAX_FLOWS: usize = 10_000;

/// Flows one source (a remote address) may have begun and not finished
/// (PX-10), as [`crate::passkeys::MAX_SIGN_INS_PER_SOURCE`].
pub const MAX_FLOWS_PER_SOURCE: usize = 16;

/// How far the provider's clock may be off this server's, in seconds,
/// when its `auth_time` is compared with when a confirmation began and
/// with now.
const CLOCK_SKEW_SECS: i64 = 60;

/// How long a provider's discovery document and keys are used before they
/// are fetched again: sign-ins begun at once (or a stranger's flood of
/// them) ask the provider once.
const DISCOVERY_FRESH: Duration = Duration::from_secs(60);
/// How long a failed discovery fetch is the answer before it is tried
/// again: while a provider is down, a begin is told so at once instead of
/// waiting out the request's timeout each time.
const DISCOVERY_RETRY: Duration = Duration::from_secs(15);

/// How long the provider is waited for, each request.
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(10);

/// What a flow is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Purpose {
    /// Signing in: the identity's linked user gets a session, and the
    /// browser goes back to `return_to` (the page the sign-in began on:
    /// the device page a TV's QR code opens, P3-07), else to the start
    /// page; or, failed, to it, else to the login page. Kept with the
    /// flow, never read from the callback.
    SignIn { return_to: Option<ReturnTo> },
    /// Linking the identity to `user`, signed in in the session whose
    /// token hash is `session` (P3-03's My profile).
    Link { user: LocalUserId, session: String },
    /// Proving again, in session `session`, that its user is who they are
    /// (P3-03's recent sign-in), with an identity linked to them.
    Confirm { user: LocalUserId, session: String },
}

/// A page of the web UI to go back to after a sign-in: a path on this
/// server, with its query, and never anywhere else. A browser takes `//x`
/// (and `/\x`, and `/<tab>/x`, which it reads as `//x`) as another host,
/// so only a path that starts with one `/`, of visible ASCII without a
/// backslash, is one; and it must still be a path here once resolved as a
/// browser resolves it (`/../..//x` is `//x`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReturnTo(String);

impl ReturnTo {
    /// The longest taken.
    const MAX: usize = 2048;

    pub fn parse(text: &str) -> Option<Self> {
        let plain = text.len() <= Self::MAX
            && text.starts_with('/')
            && !text.starts_with("//")
            && text.bytes().all(|b| b.is_ascii_graphic() && b != b'\\');
        if !plain {
            return None;
        }
        let here = url::Url::parse("http://here.invalid/").expect("a fixed URL");
        let resolved = here.join(text).ok()?;
        let stays = resolved.origin() == here.origin() && !resolved.path().starts_with("//");
        stays.then(|| Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Who the provider says signed in, its ID token checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// The provider's name, as configured.
    pub provider: String,
    pub issuer: String,
    pub subject: String,
    /// Its username at the provider, or else its email, to recognise it
    /// by.
    pub display: Option<String>,
}

/// A flow begun: where to send the browser, and the value its cookie
/// carries.
#[derive(Clone)]
pub struct Begun {
    pub url: String,
    pub browser: String,
}

impl std::fmt::Debug for Begun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Begun")
            .field("url", &self.url)
            .field("browser", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OidcError {
    /// No provider by that name.
    #[error("there is no sign-in provider called {0:?}")]
    NoSuchProvider(String),
    /// The server cannot be a client now: why, for an admin to fix.
    #[error("{0}")]
    NotConfigured(String),
    /// The provider did not answer, or not as a provider should: SSO
    /// fails, nothing else does (§24F).
    #[error("{provider} can't be reached right now")]
    Unavailable { provider: String, why: String },
    /// No flow under that `state` for this browser: never begun, over,
    /// used, or begun in another browser.
    #[error("that sign-in is over or was begun elsewhere; start again")]
    NoFlow,
    /// The ID token did not check out: a wrong signature, audience,
    /// issuer or nonce, or it expired. Logged with why; one answer.
    #[error("{provider}'s answer could not be trusted")]
    Refused { provider: String, why: String },
    /// Too many flows begun and not finished.
    #[error("too many sign-ins in progress; try again in a few minutes")]
    Busy,
    /// The OS gave no random bytes for the flow's browser binding.
    #[error(transparent)]
    NoRandomness(#[from] crate::files::NoRandomness),
}

/// One configured provider.
#[derive(Debug, Clone)]
struct Provider {
    name: String,
    issuer: String,
    client_id: String,
    /// Asked for besides `openid`, which is always.
    scopes: Vec<String>,
    secret: SecretSource,
    /// Which registration of the provider this is: the same while its
    /// name, issuer and client id stay, a new one when either changes
    /// or the provider is removed and added again. A flow finishes only
    /// with the registration it began with.
    registration: u64,
}

/// Where a provider's client secret comes from, first found first:
/// `client_secret_file`, `client_secret` (`${SF_ENV_…}` already expanded),
/// then the secret pasted in the web UI, kept in the state directory.
#[derive(Clone)]
enum SecretSource {
    /// Read at each sign-in: it may have been changed or renewed.
    File(PathBuf),
    Value(SecretString),
    /// The secret pasted in the web UI: wrapped under the master key
    /// (RFC-013), so opened through [`Secrets::get`], never read as text.
    Stored {
        secrets: Secrets,
        name: String,
    },
}

impl std::fmt::Debug for SecretSource {
    /// The path, never the secret.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SecretSource::File(path) => f.debug_tuple("File").field(path).finish(),
            SecretSource::Value(_) => f.write_str("Value(..)"),
            SecretSource::Stored { secrets, name } => {
                f.debug_tuple("Stored").field(&secrets.path(name)).finish()
            }
        }
    }
}

impl SecretSource {
    fn of(p: &OidcConfig, secrets: Option<&Secrets>) -> Self {
        match (&p.client_secret_file, &p.client_secret, secrets) {
            (Some(file), _, _) => SecretSource::File(file.clone()),
            (None, Some(value), _) => SecretSource::Value(value.clone()),
            (None, None, Some(secrets)) => SecretSource::Stored {
                secrets: secrets.clone(),
                name: p.secret_name(),
            },
            // Nowhere to keep one: a test without a state dir.
            (None, None, None) => SecretSource::File(PathBuf::from("/nonexistent")),
        }
    }

    /// The secret now, trimmed; `None` when there is none. A file is read,
    /// and a stored secret opened, off the async threads: either may be
    /// on a slow disk, and opening one may ask the TPM for the master key.
    /// The blocking task not finishing is an error, not "no secret".
    async fn read(&self) -> Result<Option<SecretString>, tokio::task::JoinError> {
        let source = self.clone();
        tokio::task::spawn_blocking(move || source.read_now()).await
    }

    /// [`SecretSource::read`], on this thread.
    #[expect(
        clippy::disallowed_methods,
        reason = "called only inside spawn_blocking (SecretSource::read)"
    )]
    fn read_now(&self) -> Option<SecretString> {
        let text = match self {
            SecretSource::File(path) => match std::fs::read_to_string(path) {
                Ok(text) => text,
                // No file is no secret; a file that cannot be read is one
                // the admin meant to give, and is said so.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
                Err(e) => {
                    tracing::warn!(
                        path = %path.display(),
                        error = %e,
                        "cannot read a sign-in provider's client secret"
                    );
                    return None;
                }
            },
            SecretSource::Value(value) => value.expose_secret().to_owned(),
            SecretSource::Stored { secrets, name } => match secrets.get_blocking(name) {
                Ok(secret) => secret?,
                Err(e) => {
                    tracing::warn!(
                        path = %secrets.path(name).display(),
                        error = %e,
                        "cannot open a sign-in provider's client secret"
                    );
                    return None;
                }
            },
        };
        let text = text.trim();
        (!text.is_empty()).then(|| SecretString::from(text))
    }

    /// Where to put one, for the log.
    fn place(&self) -> String {
        match self {
            SecretSource::File(path) => path.display().to_string(),
            SecretSource::Value(_) => "auth.oidc client_secret".to_owned(),
            SecretSource::Stored { secrets, name } => secrets.path(name).display().to_string(),
        }
    }
}

/// What the discovery document says beyond OpenID Connect Discovery,
/// which openidconnect does not read: the PKCE methods (RFC 8414), and
/// whether authorization responses carry `iss` (RFC 9207).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct MoreMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    code_challenge_methods_supported: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    authorization_response_iss_parameter_supported: Option<bool>,
}

impl AdditionalProviderMetadata for MoreMetadata {}

/// A provider's discovery document: where everything about it comes
/// from, nothing of it configured.
type Metadata = ProviderMetadata<
    MoreMetadata,
    CoreAuthDisplay,
    CoreClientAuthMethod,
    CoreClaimName,
    CoreClaimType,
    CoreGrantType,
    CoreJweContentEncryptionAlgorithm,
    CoreJweKeyManagementAlgorithm,
    CoreJsonWebKey,
    CoreResponseMode,
    CoreResponseType,
    CoreSubjectIdentifierType,
>;

/// The scopes asked for when the config names none.
pub const DEFAULT_SCOPES: [&str; 3] = ["openid", "profile", "email"];

/// How the server proves to `metadata`'s token endpoint that it is the
/// client: `client_secret_basic` where the provider offers it (or says
/// nothing, which means it, by OpenID Connect Discovery), else
/// `client_secret_post`; `None` when it offers neither.
fn token_auth(metadata: &Metadata) -> Option<AuthType> {
    let Some(offered) = metadata.token_endpoint_auth_methods_supported() else {
        return Some(AuthType::BasicAuth);
    };
    if offered.contains(&CoreClientAuthMethod::ClientSecretBasic) {
        Some(AuthType::BasicAuth)
    } else if offered.contains(&CoreClientAuthMethod::ClientSecretPost) {
        Some(AuthType::RequestBody)
    } else {
        None
    }
}

/// Whether the provider takes S256 PKCE: it lists it, or lists no
/// methods at all. One that lists only `plain` is refused: its challenge
/// would be the verifier itself.
fn takes_s256(metadata: &Metadata) -> bool {
    metadata
        .additional_metadata()
        .code_challenge_methods_supported
        .as_ref()
        .is_none_or(|methods| methods.iter().any(|m| m == "S256"))
}

/// A client of a provider, as its discovery document makes it.
type Client = CoreClient<
    openidconnect::EndpointSet,
    openidconnect::EndpointNotSet,
    openidconnect::EndpointNotSet,
    openidconnect::EndpointNotSet,
    openidconnect::EndpointMaybeSet,
    openidconnect::EndpointMaybeSet,
>;

/// A flow waiting for its callback.
struct Flow {
    provider: String,
    /// [`Provider::registration`] when it began: the flow finishes only
    /// while the provider's issuer and client id are the same.
    registration: u64,
    /// The provider's key, when it began with a callback of its own
    /// ([`own_callback_path`]); `None` for the shared one. The response
    /// is taken only at that callback.
    callback: Option<String>,
    /// The redirect URI the authorization request named, which the token
    /// request names again.
    redirect: RedirectUrl,
    purpose: Purpose,
    /// The hash of the value in the browser's cookie.
    browser: String,
    pkce: PkceCodeVerifier,
    nonce: Nonce,
    /// The provider's discovery document as it was at the start: its
    /// endpoints and keys. Shared with the cache and every other flow
    /// begun from it: up to [`MAX_FLOWS`] are held, and a document with
    /// its keys runs to tens of kilobytes.
    metadata: Arc<Metadata>,
    began: Instant,
    /// When it began by the wall clock, in Unix seconds, which a
    /// provider's `auth_time` is compared with.
    began_at: i64,
    /// The remote address that began it, if it has one.
    source: Option<String>,
}

/// Whether the server sends a request, or the browser, to `url` for the
/// provider whose issuer is `issuer`: an HTTPS address; or plain HTTP on
/// this machine, for an issuer that is plain HTTP on this machine itself
/// (the one plain HTTP issuer the config takes).
fn may_call(url: &str, issuer: &str) -> bool {
    let plain_here =
        |text: &str| url::Url::parse(text).is_ok_and(|u| u.scheme() == "http" && on_loopback(&u));
    match url::Url::parse(url) {
        Ok(u) if u.scheme() == "https" => true,
        _ => plain_here(url) && plain_here(issuer),
    }
}

/// openidconnect's HTTP client, over reqwest 0.13: oauth2 5.0 (the latest,
/// under openidconnect 4.1) supports only reqwest 0.12 itself. Made for
/// one provider: a request to an address [`may_call`] refuses is not sent.
/// Otherwise each request is sent as it is; the client follows no
/// redirect.
struct ProviderHttp {
    client: reqwest::Client,
    issuer: String,
}

/// Why [`ProviderHttp`] got no response.
#[derive(Debug, thiserror::Error)]
enum ProviderHttpError {
    #[error(transparent)]
    Send(#[from] reqwest::Error),
    #[error("the response cannot be read: {0}")]
    Response(#[from] openidconnect::http::Error),
    /// Not sent: the address is not one [`may_call`] takes.
    #[error("{0} is not an https URL")]
    NotHttps(String),
}

impl<'c> openidconnect::AsyncHttpClient<'c> for ProviderHttp {
    type Error = ProviderHttpError;
    type Future = std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<openidconnect::HttpResponse, ProviderHttpError>>
                + Send
                + Sync
                + 'c,
        >,
    >;

    fn call(&'c self, request: openidconnect::HttpRequest) -> Self::Future {
        Box::pin(async move {
            let url = request.uri().to_string();
            if !may_call(&url, &self.issuer) {
                return Err(ProviderHttpError::NotHttps(url));
            }
            let response = self.client.execute(request.try_into()?).await?;
            let mut built = openidconnect::http::Response::builder()
                .status(response.status())
                .version(response.version());
            for (name, value) in response.headers() {
                built = built.header(name, value);
            }
            Ok(built.body(response.bytes().await?.to_vec())?)
        })
    }
}

/// The server's SSO: its providers, and the flows in progress.
pub struct Oidc {
    providers: RwLock<Vec<Provider>>,
    /// The last [`Provider::registration`] handed out.
    registrations: std::sync::atomic::AtomicU64,
    /// `admin.public_url` + [`CALLBACK`]; `None` without a public URL,
    /// and then there is no SSO.
    redirect: Option<RedirectUrl>,
    /// `admin.public_url`, without a trailing `/`.
    public_url: Option<String>,
    /// Where secrets set in the web UI are; `None` in tests without.
    secrets: Option<Secrets>,
    /// Shared by every provider's [`ProviderHttp`].
    http: reqwest::Client,
    flows: Mutex<HashMap<String, Flow>>,
    lifetime: Duration,
    /// Each issuer's discovery document, and when it was fetched.
    discovered: Mutex<HashMap<String, (Instant, Arc<Metadata>)>>,
    /// Each issuer whose last fetch failed: when, and how.
    failed: Mutex<HashMap<String, (Instant, Failed)>>,
    /// One fetch at a time per issuer: begins that come while one runs
    /// wait for its answer instead of fetching too.
    fetching: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// How a discovery fetch failed, kept for [`DISCOVERY_RETRY`].
#[derive(Debug, Clone)]
enum Failed {
    NotConfigured(String),
    Unavailable(String),
}

impl std::fmt::Debug for Oidc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Oidc")
            .field("providers", &self.names())
            .field("redirect", &self.redirect)
            .finish_non_exhaustive()
    }
}

impl Default for Oidc {
    /// No providers: no SSO.
    fn default() -> Self {
        Self::new(None, None)
    }
}

/// A hash of a browser's cookie value, as a flow keeps it.
fn browser_hash(value: &str) -> String {
    blake3::hash(format!("spoolframe oidc browser {value}").as_bytes())
        .to_hex()
        .to_string()
}

/// Whether an ID token signed with `alg` may be trusted: with a key from
/// the provider's key set. Not with the client secret (HMAC), which the
/// server holds itself, and never unsigned.
fn trusted(alg: &CoreJwsSigningAlgorithm) -> bool {
    matches!(alg.key_type(), Some(t) if t != CoreJsonWebKeyType::Symmetric)
}

impl Oidc {
    /// SSO for a web UI at `public_url` (`admin.public_url`), with the
    /// secrets set in the web UI in `secrets`. No providers until
    /// [`Oidc::set_providers`].
    pub fn new(public_url: Option<&str>, secrets: Option<Secrets>) -> Self {
        let redirect = public_url.and_then(|base| {
            RedirectUrl::new(format!("{}{CALLBACK}", base.trim_end_matches('/'))).ok()
        });
        let http = reqwest::Client::builder()
            // A provider's redirect is not followed: the URLs it gives are
            // where the requests go (openidconnect's advice, against SSRF).
            .redirect(reqwest::redirect::Policy::none())
            .timeout(PROVIDER_TIMEOUT)
            .build()
            .expect("a client with no TLS roots of its own builds");
        Self {
            providers: RwLock::default(),
            registrations: std::sync::atomic::AtomicU64::new(0),
            redirect,
            public_url: public_url.map(|base| base.trim_end_matches('/').to_owned()),
            secrets,
            http,
            flows: Mutex::default(),
            lifetime: FLOW_LIFETIME,
            discovered: Mutex::default(),
            failed: Mutex::default(),
            fetching: Mutex::default(),
        }
    }

    /// The HTTP client for the provider whose issuer is `issuer`.
    fn http(&self, issuer: &str) -> ProviderHttp {
        ProviderHttp {
            client: self.http.clone(),
            issuer: issuer.to_owned(),
        }
    }

    /// Flows live `lifetime` (tests shorten it).
    pub fn with_flow_lifetime(mut self, lifetime: Duration) -> Self {
        self.lifetime = lifetime;
        self
    }

    /// The providers from now on, as the config has them (checked
    /// already): a live setting.
    ///
    /// Whether the registrations changed: a provider added, removed, or
    /// given another issuer or client id.
    pub fn set_providers(&self, config: &[OidcConfig]) -> bool {
        let mut providers = self.providers.write();
        let now = config
            .iter()
            .map(|p| {
                let name = p.name.trim().to_owned();
                // The same registration while its issuer and client id
                // stay; its secret and scopes may change under it.
                let kept = providers
                    .iter()
                    .find(|was| {
                        was.name == name && was.issuer == p.issuer && was.client_id == p.client_id
                    })
                    .map(|was| was.registration);
                Provider {
                    name,
                    issuer: p.issuer.clone(),
                    client_id: p.client_id.clone(),
                    scopes: p.scopes().into_iter().filter(|s| s != "openid").collect(),
                    secret: SecretSource::of(p, self.secrets.as_ref()),
                    registration: kept.unwrap_or_else(|| {
                        self.registrations
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                            + 1
                    }),
                }
            })
            .collect::<Vec<_>>();
        let registrations =
            |list: &[Provider]| list.iter().map(|p| p.registration).collect::<Vec<_>>();
        let changed = registrations(&providers) != registrations(&now);
        *providers = now;
        changed
    }

    /// The callback of its own (`admin.public_url` and
    /// [`own_callback_path`]) the provider `name` sends the browser back
    /// to if its discovery document does not say it sends `iss`: `None`
    /// while it is the only provider, or there is no such provider.
    pub fn own_callback(&self, name: &str) -> Option<String> {
        let providers = self.providers.read();
        if providers.len() < 2 || !providers.iter().any(|p| p.name == name) {
            return None;
        }
        let base = self.public_url.as_deref()?;
        Some(format!("{base}{}", own_callback_path(name)))
    }

    /// Log, for each provider that uses a callback of its own, the
    /// address to register at it as a redirect URI: in the background,
    /// as a provider's discovery document says whether it does. Nothing
    /// while one provider is configured. Called at start and when the
    /// providers change.
    pub fn log_own_callbacks(self: &Arc<Self>) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let providers = self.providers.read().clone();
        if providers.len() < 2 || self.redirect.is_none() {
            return;
        }
        let oidc = self.clone();
        runtime.spawn(async move {
            for provider in providers {
                let Some(url) = oidc.own_callback(&provider.name) else {
                    continue;
                };
                match oidc.discover(&provider).await {
                    Ok(metadata) if !sends_issuer(&metadata) => tracing::warn!(
                        provider = provider.name,
                        redirect_uri = url,
                        "with more than one sign-in provider, this one (its discovery document \
                         does not advertise authorization_response_iss_parameter_supported) \
                         sends the browser back to a callback of its own: register this \
                         redirect URI at the provider"
                    ),
                    Ok(_) => {}
                    Err(_) => tracing::warn!(
                        provider = provider.name,
                        redirect_uri = url,
                        "cannot read this sign-in provider's discovery document now; if it \
                         does not advertise authorization_response_iss_parameter_supported, \
                         register this redirect URI at the provider"
                    ),
                }
            }
        });
    }

    /// The providers' names, in the config's order: none without a
    /// public URL, since no provider could send the browser back.
    pub fn names(&self) -> Vec<String> {
        if self.redirect.is_none() {
            return Vec::new();
        }
        self.providers
            .read()
            .iter()
            .map(|p| p.name.clone())
            .collect()
    }

    /// The name of the provider whose issuer is `issuer`, if one is
    /// configured.
    pub fn provider_of(&self, issuer: &str) -> Option<String> {
        self.providers
            .read()
            .iter()
            .find(|p| p.issuer == issuer)
            .map(|p| p.name.clone())
    }

    fn provider(&self, name: &str) -> Result<Provider, OidcError> {
        if self.redirect.is_none() {
            return Err(OidcError::NotConfigured(
                "single sign-on needs admin.public_url, where the provider sends the browser back"
                    .into(),
            ));
        }
        self.providers
            .read()
            .iter()
            .find(|p| p.name == name)
            .cloned()
            .ok_or_else(|| OidcError::NoSuchProvider(name.to_owned()))
    }

    /// The client of `provider` as `metadata` describes it, with its
    /// secret read now (it may have been changed or renewed).
    async fn client(
        &self,
        provider: &Provider,
        metadata: &Metadata,
        redirect: RedirectUrl,
    ) -> Result<(Client, Vec<CoreJwsSigningAlgorithm>), OidcError> {
        let secret = provider.secret.read().await.map_err(|e| {
            tracing::error!(
                provider = provider.name,
                error = %e,
                "reading a sign-in provider's client secret failed"
            );
            OidcError::NotConfigured(format!(
                "{}: its client secret could not be read",
                provider.name
            ))
        })?;
        let secret = secret.ok_or_else(|| {
            // The place says where to put it; the secret is never shown.
            tracing::warn!(
                provider = provider.name,
                path = %provider.secret.place(),
                "no client secret for this sign-in provider"
            );
            OidcError::NotConfigured(format!(
                "{} has no client secret on this server",
                provider.name
            ))
        })?;
        let algs: Vec<CoreJwsSigningAlgorithm> = metadata
            .id_token_signing_alg_values_supported()
            .iter()
            .filter(|alg| trusted(alg))
            .cloned()
            .collect();
        let not_configured = |why: &str| {
            tracing::warn!(
                provider = provider.name,
                why,
                "sign-in provider cannot be used"
            );
            OidcError::NotConfigured(format!("{}: {why}", provider.name))
        };
        if !takes_s256(metadata) {
            return Err(not_configured(
                "its discovery document offers no S256 PKCE, only plain",
            ));
        }
        let auth = token_auth(metadata).ok_or_else(|| {
            not_configured(
                "its token endpoint takes neither client_secret_basic nor client_secret_post",
            )
        })?;
        // The client takes its own copy; it lives for one request.
        let client = CoreClient::from_provider_metadata(
            metadata.clone(),
            ClientId::new(provider.client_id.clone()),
            Some(ClientSecret::new(secret.expose_secret().to_owned())),
        )
        .set_auth_type(auth)
        .set_redirect_uri(redirect);
        if algs.is_empty() {
            return Err(OidcError::Unavailable {
                provider: provider.name.clone(),
                why: "it signs ID tokens with no algorithm the server trusts".into(),
            });
        }
        Ok((client, algs))
    }

    /// The provider's discovery document and keys, fetched within the
    /// last [`DISCOVERY_FRESH`].
    async fn discover(&self, provider: &Provider) -> Result<Arc<Metadata>, OidcError> {
        if let Some(known) = self.known(provider) {
            return known;
        }
        let flight = self
            .fetching
            .lock()
            .entry(provider.issuer.clone())
            .or_default()
            .clone();
        let _flight = flight.lock().await;
        // Another begin's fetch may have answered while this one waited.
        if let Some(known) = self.known(provider) {
            return known;
        }
        match self.fetch_discovery(provider).await {
            Ok(metadata) => {
                let metadata = Arc::new(metadata);
                self.failed.lock().remove(&provider.issuer);
                self.discovered
                    .lock()
                    .insert(provider.issuer.clone(), (Instant::now(), metadata.clone()));
                Ok(metadata)
            }
            Err(e) => {
                let failed = match &e {
                    OidcError::NotConfigured(why) => Some(Failed::NotConfigured(why.clone())),
                    OidcError::Unavailable { why, .. } => Some(Failed::Unavailable(why.clone())),
                    _ => None,
                };
                if let Some(failed) = failed {
                    self.failed
                        .lock()
                        .insert(provider.issuer.clone(), (Instant::now(), failed));
                }
                Err(e)
            }
        }
    }

    /// The provider's document fetched within [`DISCOVERY_FRESH`], or its
    /// fetch's failure within [`DISCOVERY_RETRY`]; `None` to fetch.
    fn known(&self, provider: &Provider) -> Option<Result<Arc<Metadata>, OidcError>> {
        if let Some((at, metadata)) = self.discovered.lock().get(&provider.issuer)
            && at.elapsed() < DISCOVERY_FRESH
        {
            return Some(Ok(metadata.clone()));
        }
        let failed = self.failed.lock();
        let (at, failed) = failed.get(&provider.issuer)?;
        (at.elapsed() < DISCOVERY_RETRY).then(|| {
            Err(match failed {
                Failed::NotConfigured(why) => OidcError::NotConfigured(why.clone()),
                Failed::Unavailable(why) => OidcError::Unavailable {
                    provider: provider.name.clone(),
                    why: why.clone(),
                },
            })
        })
    }

    async fn fetch_discovery(&self, provider: &Provider) -> Result<Metadata, OidcError> {
        let unavailable = |why: String| {
            tracing::warn!(
                provider = provider.name,
                why,
                "sign-in provider unavailable"
            );
            OidcError::Unavailable {
                provider: provider.name.clone(),
                why,
            }
        };
        let issuer =
            IssuerUrl::new(provider.issuer.clone()).map_err(|e| unavailable(e.to_string()))?;
        Metadata::discover_async(issuer, &self.http(&provider.issuer))
            .await
            .map_err(|e| match e {
                // Its keys' address, fetched with the document.
                DiscoveryError::Request(ProviderHttpError::NotHttps(url)) => {
                    insecure(&provider.name, &url)
                }
                // The document is someone else's: the issuer configured is
                // not the one it names (OpenID Connect Discovery §4.3).
                DiscoveryError::Validation(why) => {
                    tracing::warn!(
                        provider = provider.name,
                        why,
                        "sign-in provider's discovery document refused"
                    );
                    OidcError::NotConfigured(format!(
                        "{}'s discovery document does not match its configured issuer: {why}",
                        provider.name
                    ))
                }
                other => unavailable(error_chain(&other)),
            })
    }

    /// That the endpoints in `metadata` the browser and the server are sent
    /// to are ones [`may_call`] takes. The keys' address is checked as
    /// they are fetched.
    fn check_endpoints(provider: &Provider, metadata: &Metadata) -> Result<(), OidcError> {
        let authorize = Some(metadata.authorization_endpoint().as_str());
        let token = metadata.token_endpoint().map(|t| t.as_str());
        match [authorize, token]
            .into_iter()
            .flatten()
            .find(|url| !may_call(url, &provider.issuer))
        {
            Some(url) => Err(insecure(&provider.name, url)),
            None => Ok(()),
        }
    }

    /// The callback a flow with `provider` begins with, and its address:
    /// one of its own ([`own_callback_path`]) while more than one provider
    /// is configured and `metadata` does not say it sends `iss`; else the
    /// shared one.
    fn callback_for(
        &self,
        provider: &Provider,
        metadata: &Metadata,
    ) -> Result<(Option<String>, RedirectUrl), OidcError> {
        let shared = self.redirect.clone().ok_or_else(|| {
            OidcError::NotConfigured("single sign-on needs admin.public_url".into())
        })?;
        if sends_issuer(metadata) {
            return Ok((None, shared));
        }
        match self.own_callback(&provider.name) {
            None => Ok((None, shared)),
            Some(url) => {
                let redirect = RedirectUrl::new(url)
                    .map_err(|e| OidcError::NotConfigured(format!("{}: {e}", provider.name)))?;
                Ok((Some(slug(&provider.name)), redirect))
            }
        }
    }

    /// Begin a flow with `provider` for `purpose`: where to send the
    /// browser, and what its cookie must carry back.
    ///
    /// At most [`MAX_FLOWS_PER_SOURCE`] are held for one `source`.
    pub async fn begin(
        &self,
        provider: &str,
        purpose: Purpose,
        source: Option<&str>,
    ) -> Result<Begun, OidcError> {
        let provider = self.provider(provider)?;
        let metadata = self.discover(&provider).await?;
        Self::check_endpoints(&provider, &metadata)?;
        let (callback, redirect) = self.callback_for(&provider, &metadata)?;
        let (client, _) = self.client(&provider, &metadata, redirect.clone()).await?;
        let (challenge, pkce) = PkceCodeChallenge::new_random_sha256();
        let request = client
            .authorize_url(
                CoreAuthenticationFlow::AuthorizationCode,
                CsrfToken::new_random,
                Nonce::new_random,
            )
            .add_scopes(provider.scopes.iter().cloned().map(Scope::new))
            .set_pkce_challenge(challenge);
        // A confirmation is the password asked again: the provider must
        // ask too, not answer from a sign-in it remembers (A-15).
        let request = if matches!(purpose, Purpose::Confirm { .. }) {
            request
                .add_prompt(CoreAuthPrompt::Login)
                .set_max_age(Duration::ZERO)
        } else {
            request
        };
        let (url, state, nonce) = request.url();
        let browser = crate::auth::new_session_token()?.expose().to_owned();
        let mut flows = self.flows.lock();
        let now = Instant::now();
        flows.retain(|_, f| now.duration_since(f.began) < self.lifetime);
        let from_source = source.map_or(0, |source| {
            flows
                .values()
                .filter(|f| f.source.as_deref() == Some(source))
                .count()
        });
        if flows.len() >= MAX_FLOWS || from_source >= MAX_FLOWS_PER_SOURCE {
            return Err(OidcError::Busy);
        }
        flows.insert(
            state.secret().clone(),
            Flow {
                provider: provider.name.clone(),
                registration: provider.registration,
                callback,
                redirect,
                purpose,
                browser: browser_hash(&browser),
                pkce,
                nonce,
                metadata,
                began: now,
                // The system's clock, not the store's: it is held against
                // the ID token's `iat`, which the provider stamps by its own.
                began_at: crate::store::now(),
                source: source.map(str::to_owned),
            },
        );
        Ok(Begun {
            url: url.to_string(),
            browser,
        })
    }

    /// The flow under `state`, taken (a state is good once), if `browser`
    /// (its cookie's value) is the one that began it and it is not over.
    /// A callback from another browser leaves the flow for its own.
    fn take(&self, state: &str, browser: Option<&str>) -> Result<Flow, OidcError> {
        let mut flows = self.flows.lock();
        let ours = flows
            .get(state)
            .is_some_and(|f| browser.is_some_and(|b| browser_hash(b) == f.browser));
        if !ours {
            return Err(OidcError::NoFlow);
        }
        let flow = flows.remove(state).expect("just looked at");
        if flow.began.elapsed() >= self.lifetime {
            return Err(OidcError::NoFlow);
        }
        Ok(flow)
    }

    /// The provider said no (`error` in the callback, with `iss` if it
    /// had one): the flow is over. What it was for.
    pub fn decline(
        &self,
        state: &str,
        iss: Option<&str>,
        browser: Option<&str>,
        route: Option<&str>,
    ) -> Result<Purpose, (Option<Purpose>, OidcError)> {
        let flow = self.take(state, browser).map_err(|e| (None, e))?;
        if let Err(e) = came_back(&flow, route).and_then(|()| response_issuer(&flow, iss)) {
            return Err((Some(flow.purpose), e));
        }
        tracing::info!(
            provider = flow.provider,
            "the sign-in provider did not sign in"
        );
        Ok(flow.purpose)
    }

    /// The flow under `state` ends unfinished: the callback did not have
    /// the form of an authorization response. What it was for, and why.
    pub fn refuse(&self, state: &str, browser: Option<&str>) -> (Option<Purpose>, OidcError) {
        let flow = match self.take(state, browser) {
            Ok(flow) => flow,
            Err(e) => return (None, e),
        };
        let why = "the response repeats a parameter, or has both a code and an error".to_owned();
        tracing::warn!(
            provider = flow.provider,
            why,
            "a sign-in provider's authorization response was refused"
        );
        (
            Some(flow.purpose),
            OidcError::Refused {
                provider: flow.provider,
                why,
            },
        )
    }

    /// Finish the flow under `state` with the provider's `code` (and
    /// `iss`, if the callback had one): the code exchanged (with the PKCE
    /// verifier and the client secret), and the ID token checked. What it
    /// was for, and who signed in.
    pub async fn finish(
        &self,
        state: &str,
        code: &str,
        iss: Option<&str>,
        browser: Option<&str>,
        route: Option<&str>,
    ) -> Result<(Purpose, Identity), (Option<Purpose>, OidcError)> {
        let flow = self.take(state, browser).map_err(|e| (None, e))?;
        let purpose = flow.purpose.clone();
        if let Err(e) = came_back(&flow, route).and_then(|()| response_issuer(&flow, iss)) {
            return Err((Some(purpose), e));
        }
        self.exchange(flow, code)
            .await
            .map(|identity| (purpose.clone(), identity))
            .map_err(|e| (Some(purpose), e))
    }

    /// The provider `flow` began with, as configured now; [`OidcError::NoFlow`]
    /// (start again) when it is gone or its registration (issuer or
    /// client id) has changed since. Its secret may have changed: it is
    /// read after this. Asked again after each wait of the exchange.
    fn registered(&self, flow: &Flow) -> Result<Provider, OidcError> {
        match self.provider(&flow.provider) {
            Ok(p) if p.registration == flow.registration => Ok(p),
            _ => {
                tracing::info!(
                    provider = flow.provider,
                    "the sign-in provider's issuer or client id changed, or it was removed, \
                     while a sign-in was in progress"
                );
                Err(OidcError::NoFlow)
            }
        }
    }

    async fn exchange(&self, flow: Flow, code: &str) -> Result<Identity, OidcError> {
        let provider = self.registered(&flow)?;
        let name = provider.name.clone();
        // `flow.metadata`'s endpoints were checked as the flow began.
        let (client, algs) = self
            .client(&provider, &flow.metadata, flow.redirect.clone())
            .await?;
        // The secret was read for the registration the flow began with.
        self.registered(&flow)?;
        let unavailable = |why: String| {
            tracing::warn!(provider = name, why, "sign-in provider unavailable");
            OidcError::Unavailable {
                provider: name.clone(),
                why,
            }
        };
        let refused = |why: String| {
            tracing::warn!(
                provider = name,
                why,
                "a sign-in provider's ID token was refused"
            );
            OidcError::Refused {
                provider: name.clone(),
                why,
            }
        };
        let request = client
            .exchange_code(AuthorizationCode::new(code.to_owned()))
            .map_err(|e| unavailable(error_chain(&e)))?
            .set_pkce_verifier(PkceCodeVerifier::new(flow.pkce.secret().clone()));
        let tokens = request
            .request_async(&self.http(&provider.issuer))
            .await
            .map_err(|e| match e {
                RequestTokenError::Request(ProviderHttpError::NotHttps(url)) => {
                    insecure(&name, &url)
                }
                other => unavailable(error_chain(&other)),
            })?;
        let id_token = tokens
            .id_token()
            .ok_or_else(|| refused("the token response has no ID token".into()))?;
        let verifier = client.id_token_verifier().set_allowed_algs(algs);
        // A confirmation's sign-in is one made since it began, by the
        // provider's `auth_time` (A-15), which a request with `max_age`
        // gets (OpenID Connect Core §3.1.2.1): one that does not say when
        // confirms nothing. Either clock may be up to CLOCK_SKEW_SECS off.
        let verifier = if matches!(flow.purpose, Purpose::Confirm { .. }) {
            let since = flow.began_at - CLOCK_SKEW_SECS;
            let until = crate::store::now() + CLOCK_SKEW_SECS;
            verifier.set_auth_time_verifier_fn(move |at| match at {
                None => Err("it does not say when the account signed in".to_owned()),
                Some(at) if at.timestamp() < since => Err(format!(
                    "it says the account signed in at {at}, before the confirmation began"
                )),
                Some(at) if at.timestamp() > until => {
                    Err(format!("it says the account signed in at {at}, after now"))
                }
                Some(_) => Ok(()),
            })
        } else {
            verifier
        };
        let claims = id_token
            .claims(&verifier, &flow.nonce)
            .map_err(|e| refused(e.to_string()))?;
        // The answer is taken only for the registration still configured.
        self.registered(&flow)?;
        // Shown, never matched: both can change at the provider.
        let display = claims
            .preferred_username()
            .map(|u| u.as_str().to_owned())
            .or_else(|| claims.email().map(|e| e.as_str().to_owned()));
        Ok(Identity {
            provider: provider.name,
            issuer: claims.issuer().as_str().to_owned(),
            subject: claims.subject().as_str().to_owned(),
            display,
        })
    }
}

/// Whether `metadata` says its provider's authorization responses carry
/// `iss` (RFC 9207).
fn sends_issuer(metadata: &Metadata) -> bool {
    metadata
        .additional_metadata()
        .authorization_response_iss_parameter_supported
        == Some(true)
}

/// That the response to `flow` came back to the callback it began with:
/// `route` is the provider key of the callback it reached, `None` for
/// the shared one.
fn came_back(flow: &Flow, route: Option<&str>) -> Result<(), OidcError> {
    if flow.callback.as_deref() == route {
        return Ok(());
    }
    let why = format!(
        "the response came back to {}, not to {}",
        route.map_or_else(|| CALLBACK.to_owned(), own_callback_path),
        flow.callback
            .as_deref()
            .map_or_else(|| CALLBACK.to_owned(), own_callback_path),
    );
    tracing::warn!(
        provider = flow.provider,
        why,
        "a sign-in provider's authorization response was refused"
    );
    Err(OidcError::Refused {
        provider: flow.provider.clone(),
        why,
    })
}

/// That an authorization response's `iss` (RFC 9207), if it has one, is
/// the issuer of `flow`'s provider, exactly; and that it has one when the
/// provider's discovery document says its responses do. Checked before
/// the response is acted on, a code or an error.
fn response_issuer(flow: &Flow, iss: Option<&str>) -> Result<(), OidcError> {
    let expected = flow.metadata.issuer().as_str();
    let required = sends_issuer(&flow.metadata);
    let why = match iss {
        Some(iss) if iss == expected => return Ok(()),
        Some(iss) => format!("the response says it is from {iss:?}, not {expected:?}"),
        None if required => "the response does not say its issuer, which the provider's \
                             discovery document says it does"
            .to_owned(),
        None => return Ok(()),
    };
    tracing::warn!(
        provider = flow.provider,
        why,
        "a sign-in provider's authorization response was refused"
    );
    Err(OidcError::Refused {
        provider: flow.provider.clone(),
        why,
    })
}

/// `provider`'s discovery document gives `url`, which [`may_call`]
/// refuses: for an admin to take up with the provider.
fn insecure(provider: &str, url: &str) -> OidcError {
    tracing::warn!(
        provider,
        url,
        "sign-in provider's discovery document gives an address that is not https"
    );
    OidcError::NotConfigured(format!(
        "{provider}'s discovery document gives {url}, which is not an https URL"
    ))
}

/// An error with its sources, for the log: "Request failed: …: connection
/// refused".
fn error_chain(e: &dyn std::error::Error) -> String {
    let mut text = e.to_string();
    let mut source = e.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

/// One OpenID Connect provider (P3-04): Pocket ID, Authentik, Kanidm,
/// Keycloak, Google, …. Spoolframe is its confidential client, with PKCE,
/// and the callback `<admin.public_url>/auth/oidc/callback`. Its `Debug`
/// never shows the client secret.
#[derive(Debug, Clone, Uclicious)]
#[ucl(skip_builder, deny_unknown_fields)]
pub struct OidcConfig {
    /// What the buttons say: "Continue with \<name\>". Unique.
    pub name: String,
    /// The issuer, as its ID tokens' `iss` says it; its discovery document
    /// is at `<issuer>/.well-known/openid-configuration`. HTTPS, or HTTP
    /// on loopback only.
    pub issuer: String,
    pub client_id: String,
    /// A file holding the client secret. Read before `client_secret`.
    #[ucl(default)]
    pub client_secret_file: Option<PathBuf>,
    /// The client secret itself (PX-22). Meant as `${SF_ENV_NAME}`, so
    /// the secret stays in the environment: the runtime layer takes
    /// nothing else, and the provided file is plain text. Without either,
    /// the secret pasted in the web UI, kept as `secrets/oidc-<name>`
    /// under the state directory.
    #[ucl(default, map = "client_secret_of")]
    pub client_secret: Option<SecretString>,
    /// The scopes asked for; `openid profile email` if left out. `openid`
    /// is asked for whether it is listed or not.
    #[ucl(default)]
    pub scopes: Option<Vec<String>>,
}

/// `auth.oidc.client_secret` as the config gives it: a string, kept as a
/// secret from the moment it is read.
fn client_secret_of(
    src: uclicious::ObjectRef,
) -> Result<Option<SecretString>, uclicious::ObjectError> {
    let secret: String = uclicious::FromObject::try_from(src)?;
    Ok(Some(SecretString::from(secret)))
}

/// Whether `url`'s host is this machine: `localhost` or a loopback
/// address.
pub fn on_loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(d)) => d == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

impl OidcConfig {
    /// The issuer, checked: HTTPS, or HTTP on a loopback host (a provider
    /// on this machine, or a test's), with no query or fragment. Its keys
    /// are fetched from it, so plain HTTP across a network would let
    /// anyone on the way sign tokens.
    pub fn issuer_url(&self) -> Result<Url, IssuerError> {
        let invalid = |message: String| IssuerError(format!("{:?}: {message}", self.name));
        let url = Url::parse(&self.issuer)
            .map_err(|e| invalid(format!("issuer {:?}: {e}", self.issuer)))?;
        match url.scheme() {
            "https" => {}
            "http" if on_loopback(&url) => {}
            _ => {
                return Err(invalid(format!(
                    "issuer {:?} is not an https URL (http only on localhost)",
                    self.issuer
                )));
            }
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(invalid(format!(
                "issuer {:?} has a query or a fragment",
                self.issuer
            )));
        }
        Ok(url)
    }

    /// The scopes asked for.
    pub fn scopes(&self) -> Vec<String> {
        match &self.scopes {
            Some(scopes) => scopes.clone(),
            None => DEFAULT_SCOPES.map(str::to_owned).to_vec(),
        }
    }

    /// The secret it is kept as when set in the web UI: `oidc-<name>`, the
    /// name lower-cased with anything but letters and digits as `-`.
    pub fn secret_name(&self) -> String {
        oidc_secret_name(&self.name)
    }
}

/// See [`OidcConfig::secret_name`].
pub fn oidc_secret_name(name: &str) -> String {
    format!("oidc-{}", slug(name))
}

/// `name` lower-cased, each run of anything but ASCII letters and digits
/// one `-`, none at either end: a name for a file or a secret.
pub fn slug(name: &str) -> String {
    let mut slug = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_matches('-').to_owned()
}

/// An issuer that keys cannot be fetched from ([`OidcConfig::issuer_url`]):
/// the provider's name and what is wrong. The config names it under
/// `auth.oidc`.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct IssuerError(pub String);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_path_on_this_server_is_a_page_to_return_to() {
        for page in [
            "/auth/device?code=BCDF-GHJK",
            "/",
            "/profile",
            // Encoded, a slash is only a character of the path.
            "/auth/device?next=%2F%2Fevil.example",
        ] {
            assert_eq!(
                ReturnTo::parse(page).as_ref().map(ReturnTo::as_str),
                Some(page)
            );
        }
        for hostile in [
            "//evil.example",
            "///evil.example",
            "/\\evil.example",
            "\\/evil.example",
            "/\t/evil.example",
            "/\n/evil.example",
            "https://evil.example/",
            "javascript:alert(1)",
            "evil.example",
            "",
            "/a b",
            "/caf\u{e9}",
            "/../..//evil.example",
            "/./\\/evil.example",
        ] {
            assert_eq!(ReturnTo::parse(hostile), None, "{hostile:?}");
        }
        assert_eq!(ReturnTo::parse(&format!("/{}", "a".repeat(4096))), None);
    }

    #[test]
    fn only_a_provider_s_own_keys_are_trusted() {
        assert!(trusted(&CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256));
        assert!(trusted(&CoreJwsSigningAlgorithm::EcdsaP256Sha256));
        assert!(trusted(&CoreJwsSigningAlgorithm::EdDsa));
        assert!(!trusted(&CoreJwsSigningAlgorithm::HmacSha256));
        assert!(!trusted(&CoreJwsSigningAlgorithm::None));
    }

    /// A discovery document with these token auth and PKCE lists.
    fn document(auth: Option<&[&str]>, pkce: Option<&[&str]>) -> Metadata {
        let mut doc = serde_json::json!({
            "issuer": "https://id.example.org",
            "authorization_endpoint": "https://id.example.org/authorize",
            "token_endpoint": "https://id.example.org/token",
            "jwks_uri": "https://id.example.org/jwks",
            "response_types_supported": ["code"],
            "subject_types_supported": ["public"],
            "id_token_signing_alg_values_supported": ["RS256"],
        });
        if let Some(auth) = auth {
            doc["token_endpoint_auth_methods_supported"] = serde_json::json!(auth);
        }
        if let Some(pkce) = pkce {
            doc["code_challenge_methods_supported"] = serde_json::json!(pkce);
        }
        serde_json::from_value(doc).unwrap()
    }

    #[test]
    fn the_token_endpoint_is_called_as_the_provider_says_basic_first() {
        let auth = |offered| token_auth(&document(offered, None));
        assert!(matches!(auth(None), Some(AuthType::BasicAuth)));
        assert!(matches!(
            auth(Some(&["client_secret_post", "client_secret_basic"])),
            Some(AuthType::BasicAuth)
        ));
        assert!(matches!(
            auth(Some(&["client_secret_post"])),
            Some(AuthType::RequestBody)
        ));
        assert!(auth(Some(&["private_key_jwt"])).is_none());
    }

    #[test]
    fn pkce_is_s256_and_a_provider_with_only_plain_is_refused() {
        let s256 = |offered| takes_s256(&document(None, offered));
        assert!(s256(Some(&["S256", "plain"])));
        assert!(s256(None));
        assert!(!s256(Some(&["plain"])));
    }

    #[tokio::test]
    async fn the_client_secret_is_the_file_then_the_setting_then_the_pasted_one() {
        // Only paths: nothing is read from it.
        let secrets = Secrets::new(std::path::Path::new("/var/lib/spoolframe"));
        let mut p = OidcConfig {
            name: "Pocket ID".into(),
            issuer: "https://id.example.org".into(),
            client_id: "x".into(),
            client_secret_file: Some("/run/secrets/oidc".into()),
            client_secret: Some("from-env".into()),
            scopes: None,
        };
        assert!(matches!(
            SecretSource::of(&p, Some(&secrets)),
            SecretSource::File(path) if path == std::path::Path::new("/run/secrets/oidc")
        ));
        p.client_secret_file = None;
        let read = SecretSource::of(&p, Some(&secrets)).read().await.unwrap();
        assert_eq!(read.as_ref().map(|s| s.expose_secret()), Some("from-env"));
        p.client_secret = None;
        assert!(matches!(
            SecretSource::of(&p, Some(&secrets)),
            SecretSource::Stored { secrets: there, name }
                if there.path(&name) == secrets.path("oidc-pocket-id")
        ));
        assert_eq!(
            format!("{:?}", SecretSource::Value("s3cret".into())),
            "Value(..)"
        );
    }

    /// A provider's settings print without its client secret.
    #[test]
    fn a_provider_s_settings_never_print_its_client_secret() {
        let p = OidcConfig {
            name: "Pocket ID".into(),
            issuer: "https://id.example.org".into(),
            client_id: "x".into(),
            client_secret_file: None,
            client_secret: Some("hunter2-client-secret".into()),
            scopes: None,
        };
        let shown = format!("{p:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
    }

    /// Review 2026-10-11 M38: flows begun from one discovery document
    /// share it with the cache, rather than holding a copy each.
    /// While a provider is down, begins sent at once fetch its document
    /// once between them, and the ones after are told at once until
    /// [`DISCOVERY_RETRY`] is over.
    #[tokio::test]
    async fn a_provider_that_is_down_is_asked_once_and_remembered() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        let pms = MockServer::start().await;
        Mock::given(matchers::path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(503).set_delay(Duration::from_millis(200)))
            .expect(1)
            .mount(&pms)
            .await;
        let oidc = Arc::new(Oidc::new(Some("https://media.example.org/"), None));
        oidc.set_providers(&[OidcConfig {
            name: "Pocket ID".into(),
            issuer: pms.uri(),
            client_id: "x".into(),
            client_secret_file: None,
            client_secret: Some("s3cret".into()),
            scopes: None,
        }]);
        let begins = (0..4).map(|_| {
            let oidc = oidc.clone();
            tokio::spawn(async move {
                oidc.begin("Pocket ID", Purpose::SignIn { return_to: None }, None)
                    .await
            })
        });
        for begun in futures_util::future::join_all(begins).await {
            assert!(
                matches!(begun.unwrap(), Err(OidcError::Unavailable { .. })),
                "a down provider began a flow"
            );
        }
        assert!(matches!(
            oidc.begin("Pocket ID", Purpose::SignIn { return_to: None }, None)
                .await,
            Err(OidcError::Unavailable { .. })
        ));
        pms.verify().await;
    }

    #[tokio::test]
    async fn flows_share_the_cached_discovery_document() {
        let oidc = Oidc::new(Some("https://media.example.org/"), None);
        oidc.set_providers(&[OidcConfig {
            name: "Pocket ID".into(),
            issuer: "https://id.example.org".into(),
            client_id: "x".into(),
            client_secret_file: None,
            client_secret: Some("s3cret".into()),
            scopes: None,
        }]);
        let cached = Arc::new(document(None, Some(&["S256"])));
        oidc.discovered.lock().insert(
            "https://id.example.org".into(),
            (Instant::now(), cached.clone()),
        );
        for _ in 0..2 {
            oidc.begin("Pocket ID", Purpose::SignIn { return_to: None }, None)
                .await
                .unwrap();
        }
        let flows = oidc.flows.lock();
        assert_eq!(flows.len(), 2);
        assert!(flows.values().all(|f| Arc::ptr_eq(&f.metadata, &cached)));
    }

    /// An SSO with one provider at `issuer`, its discovery document taken
    /// to be `document` (as if just fetched).
    fn with_document(issuer: &str, document: Metadata) -> Oidc {
        let oidc = Oidc::new(Some("https://media.example.org/"), None);
        oidc.set_providers(&[OidcConfig {
            name: "Pocket ID".into(),
            issuer: issuer.into(),
            client_id: "x".into(),
            client_secret_file: None,
            client_secret: Some("s3cret".into()),
            scopes: None,
        }]);
        oidc.discovered
            .lock()
            .insert(issuer.into(), (Instant::now(), Arc::new(document)));
        oidc
    }

    /// [`document`] with `changes` made to it.
    fn document_changed(changes: serde_json::Value) -> Metadata {
        let mut doc = serde_json::to_value(document(None, Some(&["S256"]))).unwrap();
        for (key, value) in changes.as_object().unwrap() {
            doc[key] = value.clone();
        }
        serde_json::from_value(doc).unwrap()
    }

    #[tokio::test]
    async fn an_insecure_authorization_endpoint_is_refused() {
        let oidc = with_document(
            "https://id.example.org",
            document_changed(serde_json::json!({
                "authorization_endpoint": "http://id.example.org/authorize",
            })),
        );
        let begun = oidc
            .begin("Pocket ID", Purpose::SignIn { return_to: None }, None)
            .await;
        assert!(
            matches!(&begun, Err(OidcError::NotConfigured(why)) if why.contains("http://id.example.org/authorize")),
            "{begun:?}"
        );
    }

    #[tokio::test]
    async fn an_insecure_token_endpoint_is_refused() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        let token = MockServer::start().await;
        Mock::given(matchers::path("/token"))
            .respond_with(ResponseTemplate::new(400))
            .expect(0)
            .mount(&token)
            .await;
        let oidc = with_document(
            "https://id.example.org",
            document_changed(serde_json::json!({
                "token_endpoint": format!("{}/token", token.uri()),
            })),
        );
        let begun = oidc
            .begin("Pocket ID", Purpose::SignIn { return_to: None }, None)
            .await;
        assert!(
            matches!(&begun, Err(OidcError::NotConfigured(why)) if why.contains("/token")),
            "{begun:?}"
        );
        token.verify().await;
    }

    /// The keys are fetched with the document: an address for them that
    /// is not HTTPS (nor loopback, for a loopback issuer) is not called.
    #[tokio::test]
    async fn an_insecure_key_set_address_is_refused() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        let pms = MockServer::start().await;
        let mut doc = serde_json::to_value(document(None, Some(&["S256"]))).unwrap();
        doc["issuer"] = pms.uri().into();
        doc["authorization_endpoint"] = format!("{}/authorize", pms.uri()).into();
        doc["token_endpoint"] = format!("{}/token", pms.uri()).into();
        doc["jwks_uri"] = "http://keys.example.invalid/jwks".into();
        Mock::given(matchers::path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(doc))
            .mount(&pms)
            .await;
        let oidc = Oidc::new(Some("https://media.example.org/"), None);
        oidc.set_providers(&[OidcConfig {
            name: "Pocket ID".into(),
            issuer: pms.uri(),
            client_id: "x".into(),
            client_secret_file: None,
            client_secret: Some("s3cret".into()),
            scopes: None,
        }]);
        let begun = oidc
            .begin("Pocket ID", Purpose::SignIn { return_to: None }, None)
            .await;
        assert!(
            matches!(&begun, Err(OidcError::NotConfigured(why)) if why.contains("http://keys.example.invalid/jwks")),
            "{begun:?}"
        );
    }

    /// A provider on loopback over plain HTTP (as the config allows for
    /// its issuer) keeps its endpoints there.
    #[tokio::test]
    async fn a_loopback_issuer_may_use_plain_http_on_loopback() {
        let oidc = with_document(
            "http://127.0.0.1:9",
            document_changed(serde_json::json!({
                "issuer": "http://127.0.0.1:9",
                "authorization_endpoint": "http://127.0.0.1:9/authorize",
                "token_endpoint": "http://localhost:9/token",
                "jwks_uri": "http://[::1]:9/jwks",
            })),
        );
        oidc.begin("Pocket ID", Purpose::SignIn { return_to: None }, None)
            .await
            .unwrap();
    }

    /// A secret pasted in the web UI is kept wrapped under the master key
    /// (RFC-013): sign-in opens it, rather than reading the file as text.
    #[tokio::test]
    async fn a_client_secret_saved_in_the_web_ui_is_used() {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-oidc-stored-secret").await;
        let secrets = Secrets::new(dir.as_ref());
        let p = OidcConfig {
            name: "Pocket ID".into(),
            issuer: "https://id.example.org".into(),
            client_id: "x".into(),
            client_secret_file: None,
            client_secret: None,
            scopes: None,
        };
        secrets.set(&p.secret_name(), "s3cret").await.unwrap();
        let read = SecretSource::of(&p, Some(&secrets)).read().await.unwrap();
        assert_eq!(read.as_ref().map(|s| s.expose_secret()), Some("s3cret"));
    }

    #[test]
    fn without_a_public_url_there_are_no_providers() {
        let config = OidcConfig {
            name: "Pocket ID".into(),
            issuer: "https://id.example.org".into(),
            client_id: "x".into(),
            client_secret_file: None,
            client_secret: None,
            scopes: None,
        };
        let without = Oidc::new(None, None);
        without.set_providers(std::slice::from_ref(&config));
        assert!(without.names().is_empty());
        let with = Oidc::new(Some("https://media.example.org/"), None);
        with.set_providers(&[config]);
        assert_eq!(with.names(), ["Pocket ID"]);
        assert_eq!(
            with.redirect.as_ref().unwrap().as_str(),
            "https://media.example.org/auth/oidc/callback"
        );
    }
}
