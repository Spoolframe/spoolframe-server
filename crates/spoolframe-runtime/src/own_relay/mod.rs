//! A relay of the operator's own (P6-04): `spoolframe-server relay`, the
//! same binary with no catalog, users or admin, only an iroh relay, for
//! devices that cannot reach the server directly when n0's public relays
//! are not wanted in the path. Its URL goes in the main server's
//! `network.relays`; its key in the main server's `network.own_relays`.
//!
//! Who it relays for is by tier: the main server says which tier an
//! endpoint is in ([`crate::relay_access`]), asked once a minute at most
//! for each, and the config says which tiers are let through. A device
//! redeeming an invite connects with the invite holder's token (P6-08),
//! passed on in the question. An endpoint it carries is asked about again
//! every [`RECHECK`], and cut once it is no longer let through (P6-07,
//! glm L-1). The main server tells it when an answer no longer holds, a
//! paired server unpaired or moved to a new key: that endpoint's answers
//! are forgotten and those it carries asked about again, at once (C8-01).
//! Relayed traffic stays encrypted end to end; the relay learns only
//! which keys talk.

pub mod config;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use iroh::endpoint::{Connection, presets};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey};
use iroh_relay::server::{
    AccessControl, AcmeConfig, CertConfig, ClientRequest, ConnectionId, QuicConfig,
    RelayConfig as IrohRelay, Server, ServerConfig, TlsConfig, clients::Clients,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use spoolframe_protocol::codec::{read_frame_within, write_frame};
use spoolframe_protocol::relay_access::{
    AccessAnswer, AccessQuery, AccessRevoked, MAX_FRAME, RELAY_ACCESS_ALPN, Tier, is_relay_token,
};

pub use config::{Access, RelayConfig, RelayConfigError, Serve};

/// How long the main server's answer for an endpoint is kept, with or
/// without an invite token. It decides only whether a connection is
/// admitted: one that is carried is asked about again every [`RECHECK`].
pub const CACHE: Duration = Duration::from_secs(60);
/// How often the main server is asked again about each endpoint the relay
/// carries (P6-07, glm L-1). iroh keeps one relay connection per endpoint
/// for as long as it can, so a gate run only on connecting let a device
/// signed out, or an invite revoked, keep relaying until it happened to
/// reconnect. A carried endpoint no longer let through is cut within this
/// and one `ASK_WAIT`.
pub const RECHECK: Duration = Duration::from_secs(5);
/// The questions a recheck has open at once: the main server holds each
/// relay connection to 4 streams, and the questions of endpoints that are
/// connecting need room too.
const RECHECK_ASKS: usize = 2;
/// How long a failed answer is kept: the main server unreachable is asked
/// again soon, but not on every connection.
const FAILED_CACHE: Duration = Duration::from_secs(5);
/// How long a question may take.
const ASK_WAIT: Duration = Duration::from_secs(5);
/// The most answers kept (P6-07, glm E-2). Endpoint keys are free, so a
/// flood of fresh ones would otherwise grow the cache by its rate times
/// [`CACHE`]; past this, the answer that would expire first goes.
const MAX_ANSWERS: usize = 10_000;
/// How long an endpoint the main server said no longer holds is kept as
/// such with no fresh answer for it (X8-04), and the most kept so: one
/// that never comes back does not stay for ever. Only the main server
/// names them, so both are far above what it says in that time.
const REVOKED_FOR: Duration = Duration::from_secs(60 * 60);
const MAX_REVOKED: usize = 1_000;

/// Why the relay cannot start.
#[derive(Debug, thiserror::Error)]
pub enum RelayError {
    #[error("cannot read {path}: {message}")]
    Tls { path: String, message: String },
    #[error("cannot make the TLS config: {0}")]
    Rustls(String),
    #[error("cannot bind the endpoint that asks the main server: {0}")]
    Endpoint(String),
    #[error("cannot start the relay: {0}")]
    Spawn(String),
    #[error("the relay did not stop cleanly: {0}")]
    Stop(String),
    #[error("the relay stopped on its own: {0}")]
    Stopped(String),
}

/// Run `relay` until `stop`, then stop it ([`OwnRelay::shutdown`]). One
/// that stops on its own first, a listener failed, is an error, so the
/// process ends and its service manager can start it again, rather than
/// staying up with nothing listening.
pub async fn run_until(
    mut relay: OwnRelay,
    stop: impl std::future::Future<Output = ()>,
) -> Result<(), RelayError> {
    serve_until(&mut relay.server, stop).await?;
    tracing::info!("relay stopping");
    relay.shutdown().await.map_err(RelayError::Stop)
}

/// Wait for `stop`, or for `server` to stop on its own first, which is
/// an error ([`run_until`]).
async fn serve_until(
    server: &mut Server,
    stop: impl std::future::Future<Output = ()>,
) -> Result<(), RelayError> {
    tokio::select! {
        () = stop => Ok(()),
        stopped = server.join() => {
            let why = match stopped {
                Ok(Ok(())) => "a task ended".to_owned(),
                Ok(Err(e)) => e.to_string(),
                Err(e) => e.to_string(),
            };
            Err(RelayError::Stopped(why))
        }
    }
}

/// The most [`OwnRelay::shutdown`] waits for the endpoint that asks the
/// main server to close: a close that hangs does not hold up the stop.
const CLOSE_WAIT: Duration = Duration::from_secs(5);

/// A running relay of the operator's own. Dropping it stops it, without
/// closing its endpoint: [`OwnRelay::shutdown`] stops it cleanly.
#[derive(Debug)]
pub struct OwnRelay {
    server: Server,
    gate: Arc<Gate>,
    /// The [`recheck`] task, ended before the endpoint closes: it may
    /// ask the main server through it meanwhile.
    recheck: Option<tokio::task::JoinHandle<()>>,
}

impl OwnRelay {
    /// Where it serves HTTP, if it does.
    pub fn http_addr(&self) -> Option<std::net::SocketAddr> {
        self.server.http_addr()
    }

    /// Where it serves HTTPS, if it does.
    pub fn https_addr(&self) -> Option<std::net::SocketAddr> {
        self.server.https_addr()
    }

    /// Stop serving, then close the endpoint that asks the main server,
    /// waiting [`CLOSE_WAIT`] at most. An endpoint dropped without
    /// closing aborts its connections, and iroh logs that as an error
    /// ("Endpoint dropped without calling `Endpoint::close`").
    pub async fn shutdown(self) -> Result<(), String> {
        self.shutdown_closing(|endpoint| async move { endpoint.close().await })
            .await
    }

    /// [`OwnRelay::shutdown`], with `close` closing the endpoint: what a
    /// test watches to see what has ended by then.
    async fn shutdown_closing<C: std::future::Future<Output = ()>>(
        self,
        close: impl FnOnce(Endpoint) -> C,
    ) -> Result<(), String> {
        let served = self.server.shutdown().await.map_err(|e| e.to_string());
        if let Some(recheck) = self.recheck {
            recheck.abort();
            // Ends at its next await: aborted, it asks nothing more.
            let _ = recheck.await;
        }
        let endpoint = self.gate.asker.endpoint.clone();
        if tokio::time::timeout(CLOSE_WAIT, close(endpoint))
            .await
            .is_err()
        {
            tracing::warn!(
                secs = CLOSE_WAIT.as_secs(),
                "the endpoint that asks the main server did not close in time"
            );
        }
        served
    }
}

/// Start the relay `config` describes, as `key`, keeping what the ACME
/// server gives it under `state_dir`.
pub async fn spawn(
    config: &RelayConfig,
    key: SecretKey,
    state_dir: &Path,
) -> Result<OwnRelay, RelayError> {
    let gate = Arc::new(Gate::new(config, key).await?);
    let mut relay = IrohRelay::new(config.http);
    relay.tls = tls(&config.serve, state_dir).await?;
    relay.access = gate.clone();
    let mut server = ServerConfig::default();
    server.relay = Some(relay);
    server.quic = config.quic.map(QuicConfig::new);
    let server = Server::spawn(server)
        .await
        .map_err(|e| RelayError::Spawn(e.to_string()))?;
    // Always there, for a server spawned with a relay; if it were not,
    // carried endpoints would never be cut, so it is said, not skipped
    // (review 2026-10-11 L51).
    let recheck = match server.relay_service() {
        Some(service) => Some(tokio::spawn(recheck(
            Arc::downgrade(&gate),
            service.clients().clone(),
        ))),
        None => {
            tracing::error!(
                "the relay has no relay service: endpoints it carries are not cut when revoked"
            );
            None
        }
    };
    Ok(OwnRelay {
        server,
        gate,
        recheck,
    })
}

/// Ask again, every [`RECHECK`], about each endpoint `gate` carries, and
/// cut the connections of those no longer let through. It ends when the
/// relay does: the gate is the relay's, and goes with it.
/// The main server saying an answer no longer holds asks again at once.
async fn recheck(gate: Weak<Gate>, clients: Clients) {
    let Some(revoked) = gate.upgrade().map(|gate| gate.asker.revoked.clone()) else {
        return;
    };
    let mut every = tokio::time::interval(RECHECK);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = every.tick() => {}
            () = revoked.notified() => {}
        }
        let Some(gate) = gate.upgrade() else {
            return;
        };
        for (endpoint, connection) in gate.revoked().await {
            tracing::info!(
                endpoint = %endpoint.fmt_short(),
                "cutting an endpoint the relay no longer lets through"
            );
            clients.disconnect(endpoint, Some(connection));
        }
    }
}

/// The relay's TLS, as `serve` says; none behind a proxy. TLS 1.3 only
/// (P6-07, glm L-3): every iroh client speaks it, and rustls' defaults
/// would offer 1.2 as well.
async fn tls(serve: &Serve, state_dir: &Path) -> Result<Option<TlsConfig>, RelayError> {
    let builder = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .map_err(|e| RelayError::Rustls(e.to_string()))?
    .with_no_client_auth();
    Ok(match serve {
        Serve::Proxy => None,
        Serve::Files {
            https,
            cert_file,
            key_file,
        } => {
            let read = |path: &Path, e: &dyn std::fmt::Display| RelayError::Tls {
                path: path.display().to_string(),
                message: e.to_string(),
            };
            // Read on the blocking pool: the files may be slow to open.
            let (cert_path, key_path) = (cert_file.clone(), key_file.clone());
            let (certs, key) = tokio::task::spawn_blocking(move || {
                let certs = CertificateDer::pem_file_iter(&cert_path)
                    .map_err(|e| read(&cert_path, &e))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| read(&cert_path, &e))?;
                let key =
                    PrivateKeyDer::from_pem_file(&key_path).map_err(|e| read(&key_path, &e))?;
                Ok::<_, RelayError>((certs, key))
            })
            .await
            .map_err(|e| RelayError::Rustls(e.to_string()))??;
            let server_config = builder
                .with_single_cert(certs, key)
                .map_err(|e| RelayError::Rustls(e.to_string()))?;
            Some(TlsConfig::new(*https, CertConfig::Manual { server_config }))
        }
        Serve::Acme {
            https,
            hostname,
            contact,
            directory,
        } => {
            let acme_config = AcmeConfig::new(directory.clone())
                .domains(vec![hostname.clone()])
                .contact(vec![format!("mailto:{contact}")])
                .cache_path(state_dir.join("relay-acme"));
            Some(TlsConfig::new(
                *https,
                CertConfig::LetsEncrypt {
                    acme_config,
                    server_config_builder: builder,
                },
            ))
        }
    })
}

/// The relay's access hook: who it lets through.
#[derive(Debug)]
struct Gate {
    access: Access,
    server: EndpointId,
    asker: Asker,
    /// The connections it let through on the main server's answer, and
    /// what that answer was for: each is asked about again (L-1).
    carried: parking_lot::Mutex<HashMap<ConnectionId, Asked>>,
}

impl Gate {
    async fn new(config: &RelayConfig, key: SecretKey) -> Result<Self, RelayError> {
        Ok(Self {
            access: config.access,
            server: config.server.id,
            asker: Asker::new(key, config.server.clone()).await?,
            carried: parking_lot::Mutex::default(),
        })
    }

    /// Whether `endpoint` is let through without asking: the main server
    /// homes on it; and with everyone let through there is nothing to ask.
    fn needs_no_answer(&self, endpoint: EndpointId) -> bool {
        endpoint == self.server || self.access.everyone
    }

    /// Whether an endpoint in `tier` may relay through it.
    fn lets_through(&self, tier: Tier) -> bool {
        match tier {
            Tier::Owner => self.access.owner,
            Tier::Friend => self.access.friends,
            _ => self.access.everyone,
        }
    }

    /// The carried connections whose endpoints the main server now puts
    /// in a tier not let through, each asked about afresh
    /// ([`Gate::no_longer_let_through`]).
    async fn revoked(&self) -> Vec<(EndpointId, ConnectionId)> {
        let carried: Vec<(ConnectionId, Asked)> = self
            .carried
            .lock()
            .iter()
            .map(|(id, asked)| (*id, asked.clone()))
            .collect();
        let asked: HashSet<Asked> = carried.iter().map(|(_, asked)| asked.clone()).collect();
        let refused = self.no_longer_let_through(asked).await;
        carried
            .into_iter()
            .filter(|(_, asked)| refused.contains(asked))
            .map(|(id, (endpoint, _))| (endpoint, id))
            .collect()
    }

    /// Those of `carried` that are not to be carried on, each asked about
    /// afresh: an endpoint the main server now puts in a tier not let
    /// through; and one it said no longer holds and cannot answer for now
    /// (X8-04), which is carried on nothing until it answers afresh. Any
    /// other endpoint it cannot answer for is kept: a main server out of
    /// reach does not cut every device, and is no worse than before a
    /// recheck.
    async fn no_longer_let_through(&self, carried: HashSet<Asked>) -> HashSet<Asked> {
        let revoked = self.asker.revoked_now();
        futures_util::stream::iter(carried)
            .map(|asked| {
                let revoked = &revoked;
                async move {
                    match self.asker.fresh_tier(&asked).await {
                        Some(tier) => (!self.lets_through(tier)).then_some(asked),
                        None if revoked.contains(&asked.0) => Some(asked),
                        None => None,
                    }
                }
            })
            .buffer_unordered(RECHECK_ASKS)
            .filter_map(std::future::ready)
            .collect()
            .await
    }
}

impl AccessControl for Gate {
    async fn on_connect(&self, request: &ClientRequest) -> iroh_relay::server::Access {
        let endpoint = request.endpoint_id();
        // Only an invite holder's or a play token holder's (P8-04) token is
        // passed on: anything else in the header is no token, and does not
        // split the endpoint's answers.
        let invite = request.auth_token().filter(|token| is_relay_token(token));
        let admitted = self.needs_no_answer(endpoint) || {
            let asked = Instant::now();
            let tier = self.asker.tier(endpoint, invite.clone()).await;
            let mut admitted = self.lets_through(tier);
            if admitted {
                // Kept until `on_disconnect`, which iroh-relay calls for
                // every connection let through.
                let id = request.connection_id();
                self.carried.lock().insert(id, (endpoint, invite));
                // Said to no longer hold after it was asked: the recheck
                // that woke may have looked before this was carried.
                if self.asker.revoked_since(endpoint, asked) {
                    self.carried.lock().remove(&id);
                    admitted = false;
                }
            }
            admitted
        };
        if admitted {
            tracing::debug!(endpoint = %endpoint.fmt_short(), "relaying for an endpoint");
            iroh_relay::server::Access::Allow
        } else {
            tracing::debug!(endpoint = %endpoint.fmt_short(), "refusing an endpoint");
            iroh_relay::server::Access::Deny {
                reason: Some("this relay is for its server's own devices".into()),
            }
        }
    }

    fn on_disconnect(&self, _endpoint: EndpointId, connection: ConnectionId) {
        self.carried.lock().remove(&connection);
    }
}

/// Asks the main server which tier an endpoint is in, over one kept
/// connection, keeping each answer [`CACHE`], and hears on it which no
/// longer hold.
#[derive(Debug)]
struct Asker {
    endpoint: Endpoint,
    server: EndpointAddr,
    connection: tokio::sync::Mutex<Option<Connection>>,
    answers: Arc<parking_lot::Mutex<Answers>>,
    /// Told each time the main server says an answer no longer holds.
    revoked: Arc<tokio::sync::Notify>,
}

/// What an answer is for: an endpoint, and the invite token it connected
/// with, if any (P6-08). The same endpoint with and without one may be
/// answered differently.
type Asked = (EndpointId, Option<String>);

/// The answers kept, each until it expires, at most `max` of them.
#[derive(Debug)]
struct Answers {
    kept: HashMap<Asked, (Tier, Instant)>,
    max: usize,
    /// Moved on each time answers are forgotten: an answer asked for
    /// before is not kept, as it may be one that no longer holds.
    epoch: u64,
    /// The endpoints the main server said no longer hold, and when, each
    /// until it answers for it afresh or [`REVOKED_FOR`] (X8-04): a
    /// connection of one is not carried on through a question that fails,
    /// as other connections are. At most [`MAX_REVOKED`]; past them the
    /// one said longest ago goes.
    revoked: HashMap<EndpointId, Instant>,
    /// When the main server last said each endpoint's answer no longer
    /// holds, kept as `revoked` is but not forgotten by a fresh answer:
    /// an answer asked for before it is not let through, whatever was
    /// answered since. Bounded as `revoked` is.
    revoked_at: HashMap<EndpointId, Instant>,
}

/// Record in `marks` that `endpoint` was revoked at `now`, keeping at most
/// [`MAX_REVOKED`]: the expired go first, then the one said longest ago.
fn note_revoked(marks: &mut HashMap<EndpointId, Instant>, endpoint: EndpointId, now: Instant) {
    if marks.len() >= MAX_REVOKED && !marks.contains_key(&endpoint) {
        marks.retain(|_, at| now < *at + REVOKED_FOR);
        if let Some(oldest) = marks.iter().min_by_key(|(_, at)| **at).map(|(e, _)| *e)
            && marks.len() >= MAX_REVOKED
        {
            marks.remove(&oldest);
        }
    }
    marks.insert(endpoint, now);
}

impl Default for Answers {
    fn default() -> Self {
        Self {
            kept: HashMap::new(),
            max: MAX_ANSWERS,
            epoch: 0,
            revoked: HashMap::new(),
            revoked_at: HashMap::new(),
        }
    }
}

impl Answers {
    /// Forget what was kept for `endpoint`, with any token: it no longer
    /// holds, until the main server answers for it again.
    fn forget(&mut self, endpoint: EndpointId, now: Instant) {
        self.kept.retain(|(kept, _), _| *kept != endpoint);
        self.epoch += 1;
        note_revoked(&mut self.revoked, endpoint, now);
        note_revoked(&mut self.revoked_at, endpoint, now);
    }

    /// The main server answered `asked` afresh, on `epoch`: the answer
    /// that no longer held for its endpoint is replaced, if the question
    /// was asked after it was forgotten (one in flight across the
    /// forgetting may be the old answer) and is the endpoint's own, with
    /// no token, as a pair's or a server's connection is.
    fn answered(&mut self, asked: &Asked, epoch: u64) {
        if epoch == self.epoch && asked.1.is_none() {
            self.revoked.remove(&asked.0);
        }
    }

    /// Whether `endpoint`'s answer no longer holds, as of `now`.
    fn is_revoked(&self, endpoint: &EndpointId, now: Instant) -> bool {
        self.revoked
            .get(endpoint)
            .is_some_and(|at| now < *at + REVOKED_FOR)
    }

    /// Whether the main server said `endpoint`'s answer no longer holds
    /// at `since` or after, answered for it afresh since or not.
    fn revoked_since(&self, endpoint: &EndpointId, since: Instant) -> bool {
        self.revoked_at.get(endpoint).is_some_and(|at| *at >= since)
    }

    /// Forget every answer: what the main server said while this relay
    /// was not connected to it was not heard.
    fn forget_all(&mut self) {
        self.kept.clear();
        self.epoch += 1;
    }

    /// Keep `tier` for `asked` as [`Answers::keep`] does, if nothing was
    /// forgotten since `epoch`, when it was asked for.
    fn keep_since(&mut self, epoch: u64, asked: Asked, tier: Tier, until: Instant, now: Instant) {
        if self.epoch == epoch {
            self.keep(asked, tier, until, now);
        }
    }

    /// `asked`'s answer, if it has not expired at `now`.
    fn get(&self, asked: &Asked, now: Instant) -> Option<Tier> {
        self.kept
            .get(asked)
            .filter(|(_, until)| now < *until)
            .map(|(tier, _)| *tier)
    }

    /// Keep `tier` for `asked` until `until`. Only a full cache is
    /// swept: the expired go, and if that frees nothing, the tenth that
    /// would expire soonest. A flood of fresh keys then scans the map once
    /// per tenth of `max` new keys, not once per key, under the lock every
    /// connection's lookup takes.
    fn keep(&mut self, asked: Asked, tier: Tier, until: Instant, now: Instant) {
        if self.kept.len() >= self.max && !self.kept.contains_key(&asked) {
            self.kept.retain(|_, (_, at)| now < *at);
            if self.kept.len() >= self.max {
                let mut by_expiry: Vec<(Instant, Asked)> = self
                    .kept
                    .iter()
                    .map(|(key, (_, at))| (*at, key.clone()))
                    .collect();
                let evict = (self.max / 10).max(1);
                by_expiry.select_nth_unstable(evict - 1);
                for (_, key) in &by_expiry[..evict] {
                    self.kept.remove(key);
                }
            }
        }
        self.kept.insert(asked, (tier, until));
    }
}

impl Asker {
    async fn new(key: SecretKey, server: EndpointAddr) -> Result<Self, RelayError> {
        // Direct to the main server: it cannot ask through itself.
        let endpoint = Endpoint::builder(presets::Minimal)
            .secret_key(key)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .map_err(|e| RelayError::Endpoint(e.to_string()))?;
        Ok(Self {
            endpoint,
            server,
            connection: tokio::sync::Mutex::default(),
            answers: Arc::default(),
            revoked: Arc::default(),
        })
    }

    async fn tier(&self, endpoint: EndpointId, invite: Option<String>) -> Tier {
        let now = Instant::now();
        let asked = (endpoint, invite);
        if let Some(tier) = self.answers.lock().get(&asked, now) {
            return tier;
        }
        let epoch = self.answers.lock().epoch;
        let (tier, keep, epoch, answered) = match self.ask_within(&asked).await {
            Some((tier, epoch)) => (tier, CACHE, epoch, true),
            None => (Tier::Stranger, FAILED_CACHE, epoch, false),
        };
        let mut answers = self.answers.lock();
        if answered {
            answers.answered(&asked, epoch);
        }
        // Said to no longer hold while it was asked: the answer may be
        // that old one. Not kept either, its epoch being past.
        if answers.revoked_since(&endpoint, now) {
            return Tier::Stranger;
        }
        answers.keep_since(epoch, asked, tier, now + keep, now);
        tier
    }

    /// Whether the main server said `endpoint`'s answer no longer holds
    /// at `since` or after, whatever was answered for it since.
    fn revoked_since(&self, endpoint: EndpointId, since: Instant) -> bool {
        self.answers.lock().revoked_since(&endpoint, since)
    }

    /// `asked`'s tier, asked now whatever is kept, and kept for the
    /// connections still to come; `None` if the main server did not say.
    /// A failure replaces nothing: the answer kept stands.
    async fn fresh_tier(&self, asked: &Asked) -> Option<Tier> {
        let now = Instant::now();
        let (tier, epoch) = self.ask_within(asked).await?;
        let mut answers = self.answers.lock();
        answers.answered(asked, epoch);
        answers.keep_since(epoch, asked.clone(), tier, now + CACHE, now);
        Some(tier)
    }

    /// The endpoints the main server said no longer hold and has not
    /// answered for since (X8-04), as of now.
    fn revoked_now(&self) -> HashSet<EndpointId> {
        let now = Instant::now();
        let answers = self.answers.lock();
        answers
            .revoked
            .keys()
            .filter(|endpoint| answers.is_revoked(endpoint, now))
            .copied()
            .collect()
    }

    /// `asked`'s tier from the main server, waiting [`ASK_WAIT`] at most,
    /// and the answers' epoch as it was asked on its connection.
    async fn ask_within(&self, asked: &Asked) -> Option<(Tier, u64)> {
        match self.ask(asked).await {
            Ok(answered) => Some(answered),
            Err(Unanswered::Failed(e)) => {
                tracing::warn!(error = %e, "cannot ask the main server who an endpoint is");
                None
            }
            Err(Unanswered::Late) => {
                tracing::warn!("the main server did not say who an endpoint is in time");
                None
            }
        }
    }

    /// [`Self::ask_within`]'s question, within [`ASK_WAIT`].
    async fn ask(&self, (endpoint, invite): &Asked) -> Result<(Tier, u64), Unanswered> {
        let deadline = tokio::time::Instant::now() + ASK_WAIT;
        let connection = tokio::time::timeout_at(deadline, self.connection())
            .await
            .map_err(|_| Unanswered::Late)?
            .map_err(Unanswered::Failed)?;
        // Read once the connection is had: a new one forgets what was
        // kept before, and an answer on it is not one from before.
        let epoch = self.answers.lock().epoch;
        let asked = async {
            let (mut send, mut recv) = connection.open_bi().await.map_err(|e| e.to_string())?;
            write_frame(
                &mut send,
                &AccessQuery {
                    endpoint: endpoint.to_string(),
                    invite: invite.clone(),
                },
            )
            .await
            .map_err(|e| e.to_string())?;
            send.finish().map_err(|e| e.to_string())?;
            let answer: AccessAnswer = read_frame_within(&mut recv, MAX_FRAME)
                .await
                .map_err(|e| e.to_string())?;
            Ok::<_, String>((answer.tier, epoch))
        };
        // A failed question leaves the connection kept: one that closed is
        // dialled again by `connection`, and one still open is asked on
        // again. Dropped here, it stayed open under `hear_revoked` beside
        // the new one.
        match tokio::time::timeout_at(deadline, asked).await {
            Ok(answer) => answer.map_err(Unanswered::Failed),
            Err(_) => {
                // No answer in time, where a reset stream is one at once:
                // the connection may be dead, and QUIC would keep it until
                // its idle timeout, every question meanwhile waiting this
                // out. Closed (which ends `hear_revoked` on it too) and
                // dropped, the next question dials afresh.
                self.drop_connection(&connection).await;
                Err(Unanswered::Late)
            }
        }
    }

    /// Close `connection`, and forget it if it is still the one kept: one
    /// dialled since is left as it is.
    async fn drop_connection(&self, connection: &Connection) {
        connection.close(0u32.into(), b"no answer in time");
        let mut kept = self.connection.lock().await;
        if kept
            .as_ref()
            .is_some_and(|k| k.stable_id() == connection.stable_id())
        {
            *kept = None;
        }
    }

    /// The kept connection, dialled if there is none or it closed. A new
    /// one starts with no answer kept: what the main server said of them
    /// with none open was not heard.
    async fn connection(&self) -> Result<Connection, String> {
        let mut kept = self.connection.lock().await;
        if let Some(connection) = kept.as_ref()
            && connection.close_reason().is_none()
        {
            return Ok(connection.clone());
        }
        let connection = self
            .endpoint
            .connect(self.server.clone(), RELAY_ACCESS_ALPN)
            .await
            .map_err(|e| e.to_string())?;
        self.answers.lock().forget_all();
        tokio::spawn(hear_revoked(
            connection.clone(),
            self.answers.clone(),
            self.revoked.clone(),
        ));
        *kept = Some(connection.clone());
        Ok(connection)
    }
}

/// Why a question got no answer.
enum Unanswered {
    /// None within [`ASK_WAIT`].
    Late,
    /// The connection or the question's stream failed.
    Failed(String),
}

/// What the main server says no longer holds on `connection`, until it
/// closes: each endpoint named is forgotten from `answers`, and `revoked`
/// told, so those carried are asked about again.
async fn hear_revoked(
    connection: Connection,
    answers: Arc<parking_lot::Mutex<Answers>>,
    revoked: Arc<tokio::sync::Notify>,
) {
    while let Ok(mut recv) = connection.accept_uni().await {
        let heard = tokio::time::timeout(ASK_WAIT, read_frame_within(&mut recv, MAX_FRAME)).await;
        let Ok(Ok(AccessRevoked { endpoint })) = heard else {
            continue;
        };
        let Ok(endpoint) = crate::identity::endpoint_id(&endpoint) else {
            continue;
        };
        tracing::info!(
            endpoint = %endpoint.fmt_short(),
            "the main server says an endpoint's answer no longer holds"
        );
        answers.lock().forget(endpoint, Instant::now());
        revoked.notify_one();
    }
}

/// The relay's key in the state directory `dir` reaches, found or made.
/// It is wrapped as the server's keys are (RFC-013), under the master key
/// of that directory. The state lock is held meanwhile, so no other
/// process makes either key. A server's state directory is refused
/// first, before anything is made there, and before `delivery` loads
/// the master key systemd gave the process: a credential that does not
/// load does not hide the refusal.
///
/// An error names `dir` by the path it was opened by. The steps' own
/// log lines (a plain master key removed, say) name the path they were
/// given, which for [`OpenedDir::for_owner`](crate::files::owner::OpenedDir::for_owner)
/// is `/proc/self/fd/N`.
#[expect(
    clippy::disallowed_methods,
    reason = "called only inside spawn_blocking (relay, serve.rs)"
)]
pub fn key_in(
    dir: &crate::backup::owner::OpenedDir,
    delivery: impl FnOnce() -> Result<crate::sealing::Delivery, crate::sealing::SealingError>,
) -> anyhow::Result<SecretKey> {
    let at = dir.through();
    refuse_server_state_dir(at, dir.path()).map_err(anyhow::Error::msg)?;
    let delivery = delivery()?;
    let made = || -> anyhow::Result<SecretKey> {
        let lock = crate::backup::restore::lock_state(at)?;
        let master = crate::sealing::prepare(at, &delivery)?;
        let key = crate::identity::load_or_create_at(
            at,
            crate::identity::RELAY_KEY_FILE,
            &crate::sealing::Keyring::Known(Arc::new(master)),
        )?;
        drop(lock);
        Ok(key)
    };
    made().map_err(|e| {
        let said = named_by_path(&format!("{e:#}"), at, dir.path());
        anyhow::anyhow!(
            "in the relay's state directory {}: {said}",
            dir.path().display()
        )
    })
}

/// `text` with each mention of the directory `at` (and of the files in
/// it) put as `path`: `/proc/self/fd/7`, not `/proc/self/fd/70`.
fn named_by_path(text: &str, at: &Path, path: &Path) -> String {
    let (at, path) = (at.to_string_lossy(), path.to_string_lossy());
    if at == path {
        return text.to_owned();
    }
    let mut named = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(found) = rest.find(&*at) {
        let after = &rest[found + at.len()..];
        named.push_str(&rest[..found]);
        if after.starts_with(|c: char| c.is_ascii_digit()) {
            named.push_str(&at);
        } else {
            named.push_str(&path);
        }
        rest = after;
    }
    named.push_str(rest);
    named
}

/// `relay run` as root over a state directory user `acting_as` owns is
/// refused. The relay would serve as root, and with ACME make its
/// certificate cache as root in that user's directory, which the user
/// could then not renew. `relay id` reads or makes the key as the owner
/// and is not refused.
pub fn refuse_root_run(state_dir: &Path, acting_as: Option<u32>) -> Result<(), String> {
    match acting_as {
        None => Ok(()),
        Some(uid) => Err(format!(
            "relay run as root over {}, which belongs to user {uid}: the relay would serve as \
             root and make files as root in that user's directory. Run it as the directory's \
             owner, or through its systemd unit (on NixOS, `systemctl start \
             spoolframe-relay`). `relay id` as root works there",
            state_dir.display()
        )),
    }
}

/// Refuse a state directory that holds a server's database: the relay
/// keeps its own, apart from the server's. Its master key, lock and
/// sealing are the state directory's, and a server's there would be
/// shared with a process that never seals it, and could not run beside
/// it under one lock. `at` reaches the directory; `shown` names it.
#[expect(
    clippy::disallowed_methods,
    reason = "called only from key_in (own_relay/mod.rs), which relay (serve.rs) runs inside spawn_blocking"
)]
fn refuse_server_state_dir(at: &std::path::Path, shown: &std::path::Path) -> Result<(), String> {
    match std::fs::symlink_metadata(at.join(crate::store::DB_FILE)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!(
            "cannot look for {}: {e}",
            shown.join(crate::store::DB_FILE).display()
        )),
        Ok(_) => Err(format!(
            "{} holds a Spoolframe server's database ({}): a relay keeps a state directory of \
             its own, apart from the server's. Give it a folder of its own with --state-dir \
             (the NixOS module's services.spoolframe-relay uses /var/lib/spoolframe-relay). \
             It makes a new relay key there: put its `relay id` in the server's \
             network.own_relays",
            shown.display(),
            crate::store::DB_FILE
        )),
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {

    /// A server's state directory is refused, and one of the relay's own
    /// is not.
    #[tokio::test]
    async fn a_server_s_state_directory_is_refused() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-relay-own-dir").await;
        let dir = tmp.as_ref();
        super::refuse_server_state_dir(dir, dir).unwrap();
        std::fs::write(dir.join(crate::store::DB_FILE), b"").unwrap();
        let refused = super::refuse_server_state_dir(dir, dir).unwrap_err();
        assert!(refused.contains("a folder of its own"), "{refused}");
    }

    /// A relay over plain HTTP on a free port, for a main server that
    /// does not answer, keeping its state in `dir`.
    async fn spawned(dir: &Path) -> OwnRelay {
        let server = SecretKey::generate().public();
        let config = RelayConfig::parse(&format!(
            r#"schema = "spoolframe.relay.v1";
               server {{ key = "{server}"; addrs = ["127.0.0.1:9"]; }}
               access {{ everyone = "deny"; }}
               tls {{ mode = "proxy"; }}
               http = "127.0.0.1:0";"#
        ))
        .unwrap();
        spawn(&config, SecretKey::generate(), dir).await.unwrap()
    }

    /// On `relay run`'s SIGTERM or SIGINT, the relay closes the endpoint
    /// that asks the main server, rather than drop it: dropped, iroh
    /// aborts its connections and logs "Endpoint dropped without calling
    /// `Endpoint::close`" as an error (seen on 0.20.2 at systemd stop).
    #[tokio::test]
    async fn a_shutdown_closes_the_endpoint_that_asks_the_main_server() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-relay-close").await;
        let relay = spawned(tmp.as_ref()).await;
        let endpoint = relay.gate.asker.endpoint.clone();
        assert!(!endpoint.is_closed());
        relay.shutdown().await.unwrap();
        assert!(endpoint.is_closed());
    }

    /// The task that asks the main server again about carried endpoints
    /// has ended by the time the endpoint closes: it cannot ask through
    /// an endpoint being closed.
    #[tokio::test]
    async fn a_shutdown_ends_the_recheck_task_before_the_endpoint_closes() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-relay-recheck").await;
        let relay = spawned(tmp.as_ref()).await;
        let recheck = relay
            .recheck
            .as_ref()
            .expect("a relay service")
            .abort_handle();
        assert!(!recheck.is_finished());
        let ended_at_close = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ended = ended_at_close.clone();
        relay
            .shutdown_closing(move |endpoint| {
                ended.store(recheck.is_finished(), std::sync::atomic::Ordering::SeqCst);
                async move { endpoint.close().await }
            })
            .await
            .unwrap();
        assert!(ended_at_close.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// A state directory reached through `/proc/self/fd` as its owner:
    /// the test's own, opened as [`OpenedDir::for_owner`] opens it.
    fn opened(dir: &Path) -> crate::backup::owner::OpenedDir {
        // SAFETY: reads only.
        let me = unsafe { libc::geteuid() };
        crate::backup::owner::OpenedDir::for_owner(dir, me).unwrap()
    }

    /// No master key from systemd: what a relay run by hand has.
    fn absent() -> Result<crate::sealing::Delivery, crate::sealing::SealingError> {
        Ok(crate::sealing::Delivery::Absent)
    }

    /// A server's state directory is refused as such even when the
    /// master key systemd gave does not load: the refusal says what to
    /// do, the credential's error would not.
    #[tokio::test]
    async fn a_server_s_state_directory_is_refused_before_the_credential_is_loaded() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-relay-server-dir-cred").await;
        let state = tmp.as_ref();
        std::fs::write(state.join(crate::store::DB_FILE), b"").unwrap();
        let unloadable = || {
            Err(crate::sealing::SealingError::NotAKey {
                path: "/run/credentials/spoolframe-relay.service/master-key".into(),
            })
        };
        let refused = key_in(&opened(state), unloadable).unwrap_err();
        let refused = format!("{refused:#}");
        assert!(refused.contains("a folder of its own"), "{refused}");
    }

    /// `relay run` as root over another user's directory is refused,
    /// saying how to run it; run as that user, or by root over root's
    /// own, it is not.
    #[test]
    fn relay_run_as_root_over_another_user_s_directory_is_refused() {
        let dir = Path::new("/var/lib/private/spoolframe-relay");
        let refused = refuse_root_run(dir, Some(61234)).unwrap_err();
        assert!(refused.contains("user 61234"), "{refused}");
        assert!(refused.contains("as the directory's owner"), "{refused}");
        assert!(refused.contains("systemd unit"), "{refused}");
        assert_eq!(refuse_root_run(dir, None), Ok(()));
    }

    /// Through `/proc/self/fd`, a server's state directory is refused
    /// before anything is made there: no lock, master key or relay key.
    #[tokio::test]
    async fn a_server_s_state_directory_is_refused_through_the_opened_directory_making_nothing() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-relay-server-dir").await;
        let state = tmp.as_ref();
        std::fs::write(state.join(crate::store::DB_FILE), b"").unwrap();
        let refused = key_in(&opened(state), absent).unwrap_err();
        let refused = format!("{refused:#}");
        assert!(refused.contains("a folder of its own"), "{refused}");
        for file in [
            crate::identity::RELAY_KEY_FILE,
            crate::sealing::MASTER_KEY_FILE,
            crate::backup::restore::LOCK_FILE,
        ] {
            assert!(!state.join(file).exists(), "{file} was made");
        }
    }

    /// An error from a step names the directory by its path, never by
    /// the `/proc/self/fd` link it was reached through.
    #[tokio::test]
    async fn an_error_through_the_opened_directory_names_its_path() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-relay-named").await;
        let state = tmp.as_ref();
        let key = state.join(crate::identity::RELAY_KEY_FILE);
        std::fs::write(&key, [0u8; 32]).unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        let failed = key_in(&opened(state), absent).unwrap_err();
        let failed = format!("{failed:#}");
        assert!(!failed.contains("/proc/self/fd"), "{failed}");
        assert!(failed.contains(&key.display().to_string()), "{failed}");
    }

    #[test]
    fn only_the_opened_directory_s_own_link_is_named_by_its_path() {
        let named = named_by_path(
            "cannot read /proc/self/fd/7/relay.key; /proc/self/fd/70; /proc/self/fd/7",
            Path::new("/proc/self/fd/7"),
            Path::new("/var/lib/r"),
        );
        assert_eq!(
            named,
            "cannot read /var/lib/r/relay.key; /proc/self/fd/70; /var/lib/r"
        );
    }

    /// A systemd unit with `DynamicUser=` has its state directory under
    /// /var/lib/private, root's with mode 0700. `relay id` run as root
    /// opens the directory as root, then acts as the unit's user, who
    /// cannot pass through /var/lib/private: the key is still found or
    /// made, through the opened directory (0.21.1 stopped with
    /// "Permission denied"). Modelled as the test's own user: the
    /// directory is opened, then the one above it is closed to everyone.
    #[tokio::test]
    async fn the_key_is_made_and_read_through_a_directory_opened_before_the_one_above_closed() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        if crate::files::is_root() {
            // Root passes through any directory: nothing is modelled.
            return;
        }
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-relay-private").await;
        let private = tmp.as_ref().join("private");
        let state = private.join("spoolframe-relay");
        std::fs::create_dir_all(&state).unwrap();
        let mode = |dir: &Path, mode| {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(&state, 0o700);
        let dir = opened(&state);
        mode(&private, 0o000);
        let by_path = std::fs::metadata(state.join(crate::identity::RELAY_KEY_FILE));
        let made = key_in(&dir, absent);
        let read = key_in(&dir, absent);
        mode(&private, 0o700);
        assert_eq!(
            by_path.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied,
            "the directory above is closed"
        );
        let made = made.unwrap();
        assert_eq!(read.unwrap().public(), made.public());
        let on_disk = std::fs::metadata(state.join(crate::identity::RELAY_KEY_FILE)).unwrap();
        assert_eq!(on_disk.mode() & 0o777, 0o600);
    }
    use super::*;

    fn key(n: u8) -> Asked {
        (SecretKey::from_bytes(&[n; 32]).public(), None)
    }

    /// The second review of 0.21.2: the relay's TLS files are read off the
    /// async threads, so a slow one (here a named pipe nothing writes to
    /// yet) holds up no other task on a runtime of one thread.
    #[tokio::test(flavor = "current_thread")]
    async fn the_tls_files_are_read_off_the_async_thread() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let dir = std::env::temp_dir().join(format!(
            "sf-relay-tls-{}",
            crate::files::random_hex(4).unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cert = dir.join("cert.pem");
        let name = CString::new(cert.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` is a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        // Opens the pipe for writing after a second, so a read blocked in
        // open ends either way.
        let opener = std::thread::spawn({
            let cert = cert.clone();
            move || {
                std::thread::sleep(Duration::from_secs(1));
                drop(std::fs::OpenOptions::new().write(true).open(cert));
            }
        });
        let serve = Serve::Files {
            https: "127.0.0.1:0".parse().unwrap(),
            cert_file: cert,
            key_file: dir.join("key.pem"),
        };
        let in_time = tokio::time::timeout(Duration::from_millis(300), tls(&serve, &dir)).await;
        opener.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(in_time.is_err(), "the read held the runtime: {in_time:?}");
    }

    #[test]
    fn answers_past_the_cap_drop_the_one_that_expires_soonest() {
        let now = Instant::now();
        let mut answers = Answers {
            max: 3,
            ..Answers::default()
        };
        for n in 1..=3 {
            let until = now + Duration::from_secs(10 * u64::from(n));
            answers.keep(key(n), Tier::Stranger, until, now);
        }
        answers.keep(key(4), Tier::Owner, now + CACHE, now);
        assert_eq!(answers.kept.len(), 3);
        assert_eq!(answers.get(&key(1), now), None);
        assert_eq!(answers.get(&key(2), now), Some(Tier::Stranger));
        assert_eq!(answers.get(&key(4), now), Some(Tier::Owner));
    }

    #[test]
    fn an_expired_answer_is_not_given_and_goes_before_a_live_one() {
        let now = Instant::now();
        let mut answers = Answers {
            max: 2,
            ..Answers::default()
        };
        answers.keep(key(1), Tier::Owner, now + FAILED_CACHE, now);
        answers.keep(key(2), Tier::Owner, now + CACHE, now);
        let later = now + FAILED_CACHE + Duration::from_secs(1);
        assert_eq!(answers.get(&key(1), later), None);
        answers.keep(key(3), Tier::Owner, later + CACHE, later);
        assert_eq!(answers.get(&key(2), later), Some(Tier::Owner));
        assert_eq!(answers.get(&key(3), later), Some(Tier::Owner));
        assert_eq!(answers.kept.len(), 2);
    }

    /// What the main server revokes goes, with any token, and an answer
    /// asked for before that is not kept: it may be the one revoked.
    #[test]
    fn a_revoked_endpoint_is_forgotten_and_an_answer_asked_before_not_kept() {
        let now = Instant::now();
        let mut answers = Answers::default();
        let (endpoint, _) = key(1);
        let token = Some("sf-play.1.a".to_owned());
        answers.keep((endpoint, None), Tier::Friend, now + CACHE, now);
        answers.keep((endpoint, token.clone()), Tier::Friend, now + CACHE, now);
        answers.keep(key(2), Tier::Friend, now + CACHE, now);
        let asked = answers.epoch;
        answers.forget(endpoint, now);
        assert_eq!(answers.get(&(endpoint, None), now), None);
        assert_eq!(answers.get(&(endpoint, token), now), None);
        assert_eq!(answers.get(&key(2), now), Some(Tier::Friend));
        answers.keep_since(asked, (endpoint, None), Tier::Friend, now + CACHE, now);
        assert_eq!(answers.get(&(endpoint, None), now), None, "asked before");
        let now_asked = answers.epoch;
        answers.keep_since(
            now_asked,
            (endpoint, None),
            Tier::Stranger,
            now + CACHE,
            now,
        );
        assert_eq!(answers.get(&(endpoint, None), now), Some(Tier::Stranger));
    }

    /// The audit's C8-01: a paired server's old key, its answer kept as a
    /// friend's, is asked about again as soon as the main server says the
    /// answer no longer holds, not once it expires.
    #[tokio::test]
    async fn an_answer_the_main_server_revokes_is_asked_for_again_at_once() {
        // The main server, as far as the questions: its answer is `tier`.
        let main = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![RELAY_ACCESS_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let tier = Arc::new(parking_lot::Mutex::new(Tier::Friend));
        let (connected, relay) = tokio::sync::oneshot::channel();
        let (accepting, answering) = (main.clone(), tier.clone());
        tokio::spawn(async move {
            let connection = accepting.accept().await.unwrap().await.unwrap();
            let _ = connected.send(connection.clone());
            while let Ok((mut send, mut recv)) = connection.accept_bi().await {
                let _: AccessQuery = read_frame_within(&mut recv, MAX_FRAME).await.unwrap();
                let tier = *answering.lock();
                write_frame(&mut send, &AccessAnswer { tier })
                    .await
                    .unwrap();
                send.finish().unwrap();
            }
        });
        let asker = Asker::new(SecretKey::from_bytes(&[3; 32]), main.addr())
            .await
            .unwrap();
        let (old_key, _) = key(1);
        assert_eq!(asker.tier(old_key, None).await, Tier::Friend);
        *tier.lock() = Tier::Stranger;
        assert_eq!(asker.tier(old_key, None).await, Tier::Friend, "kept");
        let relay = relay.await.unwrap();
        let mut send = relay.open_uni().await.unwrap();
        let revoked = AccessRevoked {
            endpoint: crate::identity::endpoint_key(&old_key),
        };
        write_frame(&mut send, &revoked).await.unwrap();
        send.finish().unwrap();
        tokio::time::timeout(Duration::from_secs(10), asker.revoked.notified())
            .await
            .expect("the relay hears it");
        assert_eq!(asker.tier(old_key, None).await, Tier::Stranger);
    }

    /// The review of X8-04: an endpoint said to no longer hold stays so
    /// through an answer asked before it was said (the old answer, maybe)
    /// and through one for the endpoint with a token; an answer asked
    /// after, for the endpoint itself, ends it. One never answered for
    /// again ends with its time, and past the cap the oldest goes.
    #[test]
    fn a_revoked_endpoint_stays_so_through_a_stale_or_a_token_s_answer() {
        let now = Instant::now();
        let mut answers = Answers::default();
        let (endpoint, _) = key(1);
        let before = answers.epoch;
        answers.forget(endpoint, now);
        answers.answered(&(endpoint, None), before);
        assert!(
            answers.is_revoked(&endpoint, now),
            "asked before it was said"
        );
        let token = Some("sf-play.1.a".to_owned());
        answers.answered(&(endpoint, token), answers.epoch);
        assert!(answers.is_revoked(&endpoint, now), "a token's answer");
        answers.answered(&(endpoint, None), answers.epoch);
        assert!(!answers.is_revoked(&endpoint, now));
        answers.forget(endpoint, now);
        assert!(
            !answers.is_revoked(&endpoint, now + REVOKED_FOR),
            "timed out"
        );
        for n in 1..=MAX_REVOKED {
            let mut bytes = [7; 32];
            bytes[..2].copy_from_slice(&u16::try_from(n).unwrap().to_le_bytes());
            let later = SecretKey::from_bytes(&bytes).public();
            answers.forget(later, now + Duration::from_secs(1));
        }
        assert_eq!(answers.revoked.len(), MAX_REVOKED);
        assert!(!answers.revoked.contains_key(&endpoint), "the oldest went");
    }

    /// The audit's X8-04: a carried endpoint whose answer the main server
    /// revoked is cut at the next recheck though the main server cannot
    /// be asked then, and is let through again only once it answers
    /// afresh; an endpoint not revoked is carried on through such a
    /// failure, as before. The main server that cannot be asked resets
    /// the question's stream, which is no answer, as a question that
    /// times out is.
    #[tokio::test]
    async fn a_revoked_endpoint_is_cut_though_the_main_server_cannot_answer() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let main = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![RELAY_ACCESS_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let answering = Arc::new(AtomicBool::new(true));
        let (connected, relay) = tokio::sync::oneshot::channel();
        let (accepting, answers) = (main.clone(), answering.clone());
        // Every connection, should the relay dial again.
        tokio::spawn(async move {
            let mut connected = Some(connected);
            while let Some(incoming) = accepting.accept().await {
                let Ok(connection) = incoming.await else {
                    continue;
                };
                if let Some(connected) = connected.take() {
                    let _ = connected.send(connection.clone());
                }
                let answers = answers.clone();
                tokio::spawn(async move {
                    while let Ok((mut send, mut recv)) = connection.accept_bi().await {
                        let _: AccessQuery = read_frame_within(&mut recv, MAX_FRAME).await.unwrap();
                        if answers.load(Ordering::Acquire) {
                            write_frame(&mut send, &AccessAnswer { tier: Tier::Friend })
                                .await
                                .unwrap();
                            send.finish().unwrap();
                        } else {
                            let _ = send.reset(0u32.into());
                        }
                    }
                });
            }
        });
        let gate = Gate {
            access: Access::default(),
            server: main.id(),
            asker: Asker::new(SecretKey::from_bytes(&[4; 32]), main.addr())
                .await
                .unwrap(),
            carried: parking_lot::Mutex::default(),
        };
        let (old_key, other) = (key(1), key(2));
        for (endpoint, _) in [&old_key, &other] {
            assert_eq!(gate.asker.tier(*endpoint, None).await, Tier::Friend);
        }
        let carried: HashSet<Asked> = [old_key.clone(), other.clone()].into();
        assert!(gate.no_longer_let_through(carried.clone()).await.is_empty());
        let relay = relay.await.unwrap();
        let mut send = relay.open_uni().await.unwrap();
        let revoked = AccessRevoked {
            endpoint: crate::identity::endpoint_key(&old_key.0),
        };
        write_frame(&mut send, &revoked).await.unwrap();
        send.finish().unwrap();
        tokio::time::timeout(Duration::from_secs(10), gate.asker.revoked.notified())
            .await
            .expect("the relay hears it");
        answering.store(false, Ordering::Release);
        let cut: HashSet<Asked> = [old_key.clone()].into();
        assert_eq!(
            gate.no_longer_let_through(carried.clone()).await,
            cut,
            "the revoked key is cut, unanswered; the other is carried on"
        );
        // Blocked still: a new connection of its is no friend, and it is
        // cut again at the next recheck.
        assert_eq!(gate.asker.tier(old_key.0, None).await, Tier::Stranger);
        assert_eq!(gate.no_longer_let_through(carried.clone()).await, cut);
        answering.store(true, Ordering::Release);
        assert!(
            gate.no_longer_let_through(carried).await.is_empty(),
            "answered afresh: let through again"
        );
    }

    /// The review of 0.21.2: a question that fails on its stream leaves
    /// the relay on the one connection it has, not on a new one beside
    /// it: a failed question no longer leaves its connection open.
    #[tokio::test]
    async fn a_question_that_fails_does_not_leave_a_connection_beside_a_new_one() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let main = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![RELAY_ACCESS_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let open = Arc::new(AtomicUsize::new(0));
        let (accepting, counted) = (main.clone(), open.clone());
        // Every question's stream reset: no answer, the connection live.
        tokio::spawn(async move {
            while let Some(incoming) = accepting.accept().await {
                let Ok(connection) = incoming.await else {
                    continue;
                };
                counted.fetch_add(1, Ordering::AcqRel);
                let counted = counted.clone();
                tokio::spawn(async move {
                    while let Ok((mut send, _recv)) = connection.accept_bi().await {
                        let _ = send.reset(0u32.into());
                    }
                    counted.fetch_sub(1, Ordering::AcqRel);
                });
            }
        });
        let asker = Asker::new(SecretKey::from_bytes(&[5; 32]), main.addr())
            .await
            .unwrap();
        for n in 1..=3 {
            assert_eq!(asker.ask_within(&key(n)).await, None);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(open.load(Ordering::Acquire), 1);
    }

    /// The final review of 0.21.2: a question the main server leaves
    /// unanswered past [`ASK_WAIT`] closes its connection, so the next
    /// question dials afresh and is answered at once, rather than waiting
    /// on the stuck one until QUIC's idle timeout.
    #[tokio::test]
    async fn a_question_that_times_out_dials_again_for_the_next() {
        let main = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![RELAY_ACCESS_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let accepting = main.clone();
        // The first connection's questions are held open and never
        // answered; every later connection's are answered at once.
        tokio::spawn(async move {
            let mut first = true;
            while let Some(incoming) = accepting.accept().await {
                let Ok(connection) = incoming.await else {
                    continue;
                };
                let stuck = std::mem::take(&mut first);
                tokio::spawn(async move {
                    let mut held = Vec::new();
                    while let Ok((mut send, mut recv)) = connection.accept_bi().await {
                        if stuck {
                            held.push((send, recv));
                            continue;
                        }
                        let _: AccessQuery = read_frame_within(&mut recv, MAX_FRAME).await.unwrap();
                        write_frame(&mut send, &AccessAnswer { tier: Tier::Friend })
                            .await
                            .unwrap();
                        send.finish().unwrap();
                    }
                });
            }
        });
        let asker = Asker::new(SecretKey::from_bytes(&[6; 32]), main.addr())
            .await
            .unwrap();
        assert_eq!(asker.ask_within(&key(1)).await, None);
        let again = tokio::time::timeout(ASK_WAIT / 2, asker.ask_within(&key(2))).await;
        assert_eq!(
            again.ok().flatten().map(|(tier, _)| tier),
            Some(Tier::Friend)
        );
    }

    /// A main server whose first question is held until `release`, and
    /// then answered as a friend's; every later one is answered at once as
    /// a stranger's. `delivered` is told once the held answer is written
    /// and the stream is finished.
    async fn main_holding_its_first_answer(
        release: Arc<tokio::sync::Notify>,
    ) -> (
        Endpoint,
        tokio::sync::oneshot::Receiver<Connection>,
        tokio::sync::mpsc::Receiver<()>,
        tokio::sync::mpsc::Receiver<()>,
    ) {
        let main = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![RELAY_ACCESS_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let (connected, relay) = tokio::sync::oneshot::channel();
        let (asked, heard) = tokio::sync::mpsc::channel(1);
        let (delivered, was_delivered) = tokio::sync::mpsc::channel(1);
        let accepting = main.clone();
        tokio::spawn(async move {
            let connection = accepting.accept().await.unwrap().await.unwrap();
            let _ = connected.send(connection.clone());
            let mut first = true;
            while let Ok((mut send, mut recv)) = connection.accept_bi().await {
                let held = std::mem::take(&mut first);
                let (asked, delivered, release) =
                    (asked.clone(), delivered.clone(), release.clone());
                tokio::spawn(async move {
                    let _: AccessQuery = read_frame_within(&mut recv, MAX_FRAME).await.unwrap();
                    let tier = if held {
                        asked.send(()).await.unwrap();
                        release.notified().await;
                        Tier::Friend
                    } else {
                        Tier::Stranger
                    };
                    write_frame(&mut send, &AccessAnswer { tier })
                        .await
                        .unwrap();
                    send.finish().unwrap();
                    if held {
                        delivered.send(()).await.unwrap();
                    }
                });
            }
        });
        (main, relay, heard, was_delivered)
    }

    /// Tell `asker`, over `relay`, that `endpoint`'s answer no longer holds.
    async fn revoke(relay: &Connection, asker: &Asker, endpoint: EndpointId) {
        let mut send = relay.open_uni().await.unwrap();
        let revoked = AccessRevoked {
            endpoint: crate::identity::endpoint_key(&endpoint),
        };
        write_frame(&mut send, &revoked).await.unwrap();
        send.finish().unwrap();
        tokio::time::timeout(Duration::from_secs(10), asker.revoked.notified())
            .await
            .expect("the relay hears it");
    }

    /// An endpoint's question held at the main server, and the endpoint
    /// then said over the relay to hold no longer: the old answer is in
    /// flight across its revocation.
    struct InFlight {
        asker: Arc<Asker>,
        endpoint: EndpointId,
        release: Arc<tokio::sync::Notify>,
        delivered: tokio::sync::mpsc::Receiver<()>,
        asking: tokio::task::JoinHandle<Tier>,
        _main: Endpoint,
    }

    impl InFlight {
        async fn revoked_while_asked() -> Self {
            let release = Arc::new(tokio::sync::Notify::new());
            let (main, relay, mut heard, delivered) =
                main_holding_its_first_answer(release.clone()).await;
            let asker = Arc::new(
                Asker::new(SecretKey::from_bytes(&[6; 32]), main.addr())
                    .await
                    .unwrap(),
            );
            let (endpoint, _) = key(1);
            let asking = tokio::spawn({
                let asker = asker.clone();
                async move { asker.tier(endpoint, None).await }
            });
            heard.recv().await.unwrap();
            revoke(&relay.await.unwrap(), &asker, endpoint).await;
            Self {
                asker,
                endpoint,
                release,
                delivered,
                asking,
                _main: main,
            }
        }

        /// The old answer let go of, sent, and taken: the tier it gave.
        async fn old_answer(mut self) -> Tier {
            self.release.notify_one();
            tokio::time::timeout(ASK_WAIT / 2, self.delivered.recv())
                .await
                .expect("the old answer is sent")
                .unwrap();
            // Far short of the wait a lost answer would have taken.
            tokio::time::timeout(ASK_WAIT / 2, self.asking)
                .await
                .expect("the answer was received, not waited for")
                .unwrap()
        }
    }

    /// The review of 0.21.2: an answer in flight when the main server says
    /// the endpoint's answer no longer holds may be that old answer, and
    /// does not let a new connection through. The old answer is received,
    /// well within the wait for one, and then rejected: a question that
    /// timed out would give the same tier.
    #[tokio::test]
    async fn an_answer_in_flight_across_its_revocation_lets_nothing_through() {
        let in_flight = InFlight::revoked_while_asked().await;
        assert_eq!(in_flight.old_answer().await, Tier::Stranger);
    }

    /// The second review of 0.21.2: an answer from before the revocation
    /// is rejected whatever is answered after it. A fresh question for the
    /// endpoint that finishes first replaces the revocation's mark for a
    /// recheck, but not the fact that the old answer was asked for before.
    #[tokio::test]
    async fn a_fresh_answer_does_not_let_an_older_one_through() {
        let in_flight = InFlight::revoked_while_asked().await;
        // The fresh question completes first.
        assert_eq!(
            in_flight.asker.tier(in_flight.endpoint, None).await,
            Tier::Stranger
        );
        assert_eq!(
            in_flight.old_answer().await,
            Tier::Stranger,
            "the old answer was let through"
        );
    }

    /// The review of 0.21.2: a relay whose server stops on its own is
    /// an error, not a process left running with nothing listening, which
    /// its service manager would never restart.
    #[tokio::test]
    async fn a_relay_whose_server_stops_on_its_own_ends_in_an_error() {
        // A server with nothing to serve: its supervisor ends at once.
        let mut server = Server::spawn(ServerConfig::default()).await.unwrap();
        let ran = tokio::time::timeout(
            Duration::from_secs(10),
            serve_until(&mut server, std::future::pending()),
        )
        .await
        .expect("ends");
        assert!(ran.is_err());
    }

    /// P6-08: an endpoint's answer with an invite token is not its answer
    /// without one, nor with another token.
    #[test]
    fn answers_are_kept_by_endpoint_and_token() {
        let now = Instant::now();
        let mut answers = Answers::default();
        let (endpoint, _) = key(1);
        let token = Some("sf-invite.1.a".to_owned());
        answers.keep((endpoint, token.clone()), Tier::Friend, now + CACHE, now);
        answers.keep((endpoint, None), Tier::Stranger, now + CACHE, now);
        assert_eq!(answers.get(&(endpoint, token), now), Some(Tier::Friend));
        assert_eq!(answers.get(&(endpoint, None), now), Some(Tier::Stranger));
        let other = Some("sf-invite.1.b".to_owned());
        assert_eq!(answers.get(&(endpoint, other), now), None);
    }
}
