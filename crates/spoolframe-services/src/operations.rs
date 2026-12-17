//! Bounded, process-local mutation outcomes, for any protocol. Pending
//! work survives the requesting stream; expired IDs and IDs from earlier
//! processes are refused.
//!
//! Each pool is shared, so no one may take much of it (PX-10, finding 6):
//! an entry reserves what its kind of outcome can be, not the largest one,
//! and each endpoint and each user may hold only a share of the pool.
//!
//! The pools ([`Budgets`]) are shared by every protocol: an endpoint's and
//! a user's shares count what they hold through all of them together.
//! Each protocol reads and writes its own outcomes, of its own type,
//! through an [`Operations`] of its own; they are held with their charges
//! in the shared pools, so an outcome goes when its charge does, whichever
//! protocol's call drops it. Nothing else passes between protocols. What
//! a request is (its [`Class`]) and what its outcome took and did (its
//! [`Completion`]) the protocol's handler says.

use parking_lot::Mutex;
use std::any::Any;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::Arc;
use tokio::sync::watch;

/// How far ahead an operation may expire: a client's retries of one
/// mutation all fall within it.
pub const WINDOW_MS: u64 = 15 * 60 * 1000;

/// The largest outcome kept (1 MiB). A handler replaces a larger one with
/// a small refusal of its own before it finishes the operation.
pub const MAX_OUTCOME: usize = 1 << 20;

const MAX_OPERATIONS: usize = 4096;
const MAX_BYTES: usize = 64 << 20;

/// The anonymous pools' room: anonymous outcomes cannot consume
/// signed-in capacity.
const ANONYMOUS_OPERATIONS: usize = 512;
const ANONYMOUS_BYTES: usize = 8 << 20;

/// One endpoint, or one user, may hold this share of a pool's entries and
/// bytes (1/8): it can fill the pool only with seven others.
pub const OWNER_SHARE: usize = 8;

/// How long an outcome kept briefly is kept once it is known: long enough
/// for a client's retry after a lost reply, short enough that sign-in
/// attempts cannot hold an anonymous pool, nor a player's reports a
/// user's share, for an operation's whole 15 minutes. An outcome that
/// changed nothing is not kept at all ([`Completion::changed_nothing`]).
pub const KEPT_BRIEFLY_MS: u64 = 30_000;

/// The pools an operation can be held in. Anonymous requests are made
/// before any session is checked, so they cannot take signed-in capacity;
/// and they are held in two pools of their own (finding 48): sign-ins
/// that a rate limit meters, and requests that draw on none, held by
/// what they wait on. Endpoint ids are free, so an endpoint's share alone
/// does not keep strangers from filling a pool between them; this keeps
/// a flood of the one kind from taking the other's room.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Pool {
    SignedIn,
    SignIn,
    Device,
}

impl Pool {
    /// Whether it holds requests made before any session is checked.
    pub fn anonymous(self) -> bool {
        !matches!(self, Self::SignedIn)
    }

    /// Its name, as a span records it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SignedIn => "signed_in",
            Self::SignIn => "sign_in",
            Self::Device => "device",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::SignedIn => 0,
            Self::SignIn => 1,
            Self::Device => 2,
        }
    }
}

/// What a request is, to its operation: the handler says, at begin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Class {
    /// The pool it is held in.
    pub pool: Pool,
    /// What its outcome may take, reserved while it runs.
    pub reserve: usize,
    /// How long its outcome is kept, if less than its pool's.
    pub kept_ms: Option<u64>,
}

/// What an operation's outcome is: the handler says, at finish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion<O> {
    /// What every waiter on it, and a replay, is answered with.
    pub outcome: O,
    /// What it takes, as the pools count it.
    pub accounted: usize,
    /// Whether it left nothing that running it again could not do again:
    /// a refusal or failure, or a wait still pending. Such an outcome, kept
    /// briefly, is not kept at all: a retry runs again.
    pub changed_nothing: bool,
}

/// The operation a request names.
#[derive(Debug, Clone, Copy)]
pub struct OperationId<'a> {
    pub id: &'a str,
    /// The process it was begun with.
    pub instance: &'a str,
    pub expires_at_ms: u64,
}

/// Why an operation was not looked up or begun.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Its id was used with another request.
    Conflict,
    /// It was begun with an earlier process.
    Restarted,
    /// It expired.
    Expired,
    /// Its id is empty or too long, or it expires past [`WINDOW_MS`].
    Invalid,
    /// Its pool, or its owners' shares of it, have no room.
    Full,
}

impl Refusal {
    /// Its name, as a span records it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Conflict => "conflict",
            Self::Restarted => "restarted",
            Self::Expired => "expired",
            Self::Invalid => "invalid",
            Self::Full => "full",
        }
    }
}

/// Who an operation is counted against: the endpoint it came from, and
/// for a signed-in request the user of its session.
#[derive(Debug, Clone, Copy)]
pub struct Owner<'a> {
    pub endpoint: &'a str,
    pub user: Option<&'a str>,
}

/// An entry's place in a pool: its protocol, its endpoint and its id.
type Key = (&'static str, String, String);

/// What an entry holds of a pool.
#[derive(Debug)]
struct Charge {
    fingerprint: [u8; 32],
    expires: u64,
    /// What it reserves while pending, then what its outcome takes.
    bytes: usize,
    /// The user whose session made it; `None` in an anonymous pool.
    user: Option<String>,
    /// [`Class::kept_ms`].
    kept_ms: Option<u64>,
    /// Its outcome: an [`Outcome`] of its protocol's type, which only that
    /// protocol's [`Operations`] reads (the key names the protocol). Held
    /// here, not by the protocol, so whichever protocol's call drops the
    /// charge drops the outcome with it, and the pool's limits bound every
    /// protocol's kept replies.
    outcome: Box<dyn Any + Send + Sync>,
}

#[derive(Debug)]
struct Ledger {
    charges: Mutex<HashMap<Key, Charge>>,
    max_operations: usize,
    max_bytes: usize,
    /// How long a known outcome is kept, if less than its operation's
    /// expiry.
    kept_ms: Option<u64>,
}

impl Ledger {
    fn signed_in() -> Self {
        Self {
            charges: Mutex::default(),
            max_operations: MAX_OPERATIONS,
            max_bytes: MAX_BYTES,
            kept_ms: None,
        }
    }

    fn anonymous() -> Self {
        Self {
            charges: Mutex::default(),
            max_operations: ANONYMOUS_OPERATIONS,
            max_bytes: ANONYMOUS_BYTES,
            kept_ms: Some(KEPT_BRIEFLY_MS),
        }
    }

    /// Whether the bytes `charges` hold fit this pool, and the bytes
    /// `endpoint` and `user` hold fit their shares of it.
    fn within(&self, charges: &HashMap<Key, Charge>, endpoint: &str, user: Option<&str>) -> bool {
        let share = self.max_bytes / OWNER_SHARE;
        let bytes = |of: &dyn Fn(&str, &Charge) -> bool| -> usize {
            charges
                .iter()
                .filter(|((_, peer, _), charge)| of(peer, charge))
                .map(|(_, charge)| charge.bytes)
                .sum()
        };
        bytes(&|_, _| true) <= self.max_bytes
            && bytes(&|peer, _| peer == endpoint) <= share
            && user.is_none_or(|user| {
                bytes(&|_, charge| charge.user.as_deref() == Some(user)) <= share
            })
    }
}

/// The pools every protocol's [`Operations`] count against, built once by
/// the runtime and given to each handler.
#[derive(Debug, Clone)]
pub struct Budgets(Arc<[Ledger; 3]>);

impl Default for Budgets {
    fn default() -> Self {
        Self(Arc::new([
            Ledger::signed_in(),
            Ledger::anonymous(),
            Ledger::anonymous(),
        ]))
    }
}

impl Budgets {
    fn ledger(&self, pool: Pool) -> &Ledger {
        &self.0[pool.index()]
    }

    /// The entries and bytes `pool` may hold.
    pub fn capacity(&self, pool: Pool) -> (usize, usize) {
        let ledger = self.ledger(pool);
        (ledger.max_operations, ledger.max_bytes)
    }

    /// The entries and bytes one endpoint, or one user, may hold of `pool`.
    pub fn share(&self, pool: Pool) -> (usize, usize) {
        let (operations, bytes) = self.capacity(pool);
        (operations / OWNER_SHARE, bytes / OWNER_SHARE)
    }

    /// The entries and bytes `pool` holds, of every protocol.
    pub fn held(&self, pool: Pool) -> (usize, usize) {
        let charges = self.ledger(pool).charges.lock();
        (
            charges.len(),
            charges.values().map(|charge| charge.bytes).sum(),
        )
    }
}

/// One protocol's operations: its outcomes, typed `O`, held against the
/// shared [`Budgets`].
#[derive(Debug)]
pub struct Operations<O> {
    protocol: &'static str,
    budgets: Budgets,
    /// Its outcomes are its charges' ([`Charge::outcome`]).
    outcome: PhantomData<fn() -> O>,
}

/// An outcome, `None` while its operation runs.
type Outcome<O> = watch::Receiver<Option<O>>;

#[derive(Debug)]
pub struct Invocation<O> {
    pub outcome: watch::Receiver<Option<O>>,
    /// The right to run it, and to finish it ([`Operations::finish`]):
    /// `None` when it is running or ran already.
    pub execute: Option<Ticket<O>>,
}

/// What finishes a begun operation.
#[derive(Debug)]
pub struct Ticket<O> {
    pool: Pool,
    endpoint: String,
    id: String,
    send: watch::Sender<Option<O>>,
}

impl<O: Clone + Send + Sync + 'static> Operations<O> {
    /// `protocol`'s operations, counted against `budgets`.
    pub fn new(protocol: &'static str, budgets: Budgets) -> Self {
        Self {
            protocol,
            budgets,
            outcome: PhantomData,
        }
    }

    fn key(&self, endpoint: &str, id: &str) -> Key {
        (self.protocol, endpoint.to_owned(), id.to_owned())
    }

    /// Drops the charges expired at `now`, of every protocol, and their
    /// outcomes with them.
    fn prune(charges: &mut HashMap<Key, Charge>, now: u64) {
        charges.retain(|_, charge| charge.expires > now);
    }

    /// The invocation `key` names, if any.
    fn existing(
        charges: &HashMap<Key, Charge>,
        key: &Key,
        fingerprint: [u8; 32],
    ) -> Result<Option<Invocation<O>>, Refusal> {
        let Some(charge) = charges.get(key) else {
            return Ok(None);
        };
        if charge.fingerprint != fingerprint {
            return Err(Refusal::Conflict);
        }
        let outcome = charge
            .outcome
            .downcast_ref::<Outcome<O>>()
            .expect("a charge's outcome is of the type of the protocol its key names");
        Ok(Some(Invocation {
            outcome: outcome.clone(),
            execute: None,
        }))
    }

    /// Recover an existing invocation without admitting unauthenticated work.
    /// Exact replays (including logout) keep their outcome after session revocation.
    pub fn lookup(
        &self,
        pool: Pool,
        endpoint: &str,
        instance: &str,
        operation: OperationId<'_>,
        fingerprint: [u8; 32],
        now: u64,
    ) -> Result<Option<Invocation<O>>, Refusal> {
        validate(instance, operation, now)?;
        let mut charges = self.budgets.ledger(pool).charges.lock();
        Self::prune(&mut charges, now);
        Self::existing(&charges, &self.key(endpoint, operation.id), fingerprint)
    }

    /// Admit `operation` for `owner`, in its class's pool, reserving what
    /// its class does for its outcome. In an `operation` span, whose
    /// outcome is `begun`, `joined` (one begun before, running or done) or
    /// the refusal: never the endpoint, user or id.
    #[tracing::instrument(
        name = "operation",
        level = "debug",
        skip_all,
        fields(
            protocol = self.protocol,
            call = "begin",
            pool = class.pool.as_str(),
            outcome = tracing::field::Empty,
        )
    )]
    pub fn begin(
        &self,
        owner: Owner<'_>,
        instance: &str,
        operation: OperationId<'_>,
        fingerprint: [u8; 32],
        class: Class,
        now: u64,
    ) -> Result<Invocation<O>, Refusal> {
        let begun = self.admit(owner, instance, operation, fingerprint, class, now);
        let outcome = match &begun {
            Ok(invocation) if invocation.execute.is_some() => "begun",
            Ok(_) => "joined",
            Err(refusal) => refusal.as_str(),
        };
        tracing::Span::current().record("outcome", outcome);
        begun
    }

    /// [`Operations::begin`], in its span.
    fn admit(
        &self,
        owner: Owner<'_>,
        instance: &str,
        operation: OperationId<'_>,
        fingerprint: [u8; 32],
        class: Class,
        now: u64,
    ) -> Result<Invocation<O>, Refusal> {
        validate(instance, operation, now)?;
        let ledger = self.budgets.ledger(class.pool);
        let key = self.key(owner.endpoint, operation.id);
        let mut charges = ledger.charges.lock();
        Self::prune(&mut charges, now);
        if let Some(invocation) = Self::existing(&charges, &key, fingerprint)? {
            return Ok(invocation);
        }
        let reserve = class.reserve.min(MAX_OUTCOME);
        let held = |of: &dyn Fn(&Key, &Charge) -> bool| {
            charges
                .iter()
                .filter(|(key, charge)| of(key, charge))
                .fold((0, 0), |(n, bytes), (_, charge)| {
                    (n + 1, bytes + charge.bytes)
                })
        };
        let (share_ops, share_bytes) = (
            ledger.max_operations / OWNER_SHARE,
            ledger.max_bytes / OWNER_SHARE,
        );
        let user_held = owner
            .user
            .map(|user| held(&|_, charge| charge.user.as_deref() == Some(user)));
        // The pool's last share is for users holding nothing (finding 49):
        // eight users at their shares would fill it, and users are few, so
        // one more always has room for its first. Endpoints are not
        // reserved for: they are free, and any number could ask.
        let (pool_ops, pool_bytes) = match user_held {
            Some((n, _)) if n > 0 => (
                ledger.max_operations - share_ops,
                ledger.max_bytes - share_bytes,
            ),
            _ => (ledger.max_operations, ledger.max_bytes),
        };
        // An endpoint's share counts its entries of every protocol.
        let room = fits(held(&|_, _| true), reserve, pool_ops, pool_bytes)
            && fits(
                held(&|(_, peer, _), _| peer == owner.endpoint),
                reserve,
                share_ops,
                share_bytes,
            )
            && user_held.is_none_or(|held| fits(held, reserve, share_ops, share_bytes));
        if !room {
            return Err(Refusal::Full);
        }
        let (send, outcome) = watch::channel(None);
        charges.insert(
            key,
            Charge {
                fingerprint,
                expires: operation.expires_at_ms,
                bytes: reserve,
                user: owner.user.map(str::to_owned),
                kept_ms: class.kept_ms,
                outcome: Box::new(outcome.clone()),
            },
        );
        Ok(Invocation {
            outcome,
            execute: Some(Ticket {
                pool: class.pool,
                endpoint: owner.endpoint.to_owned(),
                id: operation.id.to_owned(),
                send,
            }),
        })
    }

    /// The outcome of `ticket`'s operation is `completion`, at `now`. It
    /// is kept at its own size, which may be more than was reserved for
    /// it, up to [`MAX_OUTCOME`], while the pool and its owners' shares
    /// still have room for that; otherwise it is not kept. In an
    /// `operation` span, whose outcome is `kept`, `dropped` or `expired`.
    #[tracing::instrument(
        name = "operation",
        level = "debug",
        skip_all,
        fields(
            protocol = self.protocol,
            call = "finish",
            pool = ticket.pool.as_str(),
            outcome = tracing::field::Empty,
        )
    )]
    pub fn finish(&self, ticket: Ticket<O>, completion: Completion<O>, now: u64) {
        let Ticket {
            pool,
            endpoint,
            id,
            send,
        } = ticket;
        let ledger = self.budgets.ledger(pool);
        let key = self.key(&endpoint, &id);
        let mut charges = ledger.charges.lock();
        // Expired and pruned while it ran: nothing to keep it in.
        let expired = !charges.contains_key(&key);
        let dropped = match charges.get_mut(&key) {
            None => false,
            Some(charge) => match charge.kept_ms.or(ledger.kept_ms) {
                // Requests waiting on it hold its outcome already.
                Some(_) if completion.changed_nothing => true,
                kept => {
                    let bytes = completion.accounted;
                    let reserved = std::mem::replace(&mut charge.bytes, bytes);
                    if let Some(kept) = kept {
                        charge.expires = charge.expires.min(now.saturating_add(kept));
                    }
                    let user = charge.user.clone();
                    // Admission counted what it reserved; an outcome kept
                    // larger than that past the pool's bytes would hold
                    // them to expiry (finding 55). Only outcomes whose size
                    // the requester chooses outgrow their reservation (a
                    // passkey ceremony's credential ids), and running one
                    // of those again on a retry is harmless.
                    bytes > MAX_OUTCOME
                        || (bytes > reserved
                            && !ledger.within(&charges, &endpoint, user.as_deref()))
                }
            },
        };
        if dropped {
            charges.remove(&key);
        }
        let outcome = match (expired, dropped) {
            (true, _) => "expired",
            (false, true) => "dropped",
            (false, false) => "kept",
        };
        tracing::Span::current().record("outcome", outcome);
        send.send_replace(Some(completion.outcome));
    }
}

fn validate(instance: &str, operation: OperationId<'_>, now: u64) -> Result<(), Refusal> {
    if operation.instance != instance {
        return Err(Refusal::Restarted);
    }
    if operation.expires_at_ms <= now {
        return Err(Refusal::Expired);
    }
    if operation.expires_at_ms > now.saturating_add(WINDOW_MS)
        || operation.id.is_empty()
        || operation.id.len() > 128
    {
        return Err(Refusal::Invalid);
    }
    Ok(())
}

/// Whether `reserve` more bytes and one more entry fit `held`, the
/// entries and bytes already held, within `ops` and `bytes`.
fn fits(held: (usize, usize), reserve: usize, ops: usize, bytes: usize) -> bool {
    held.0 < ops && held.1 + reserve <= bytes
}

pub fn now_ms() -> u64 {
    // Wall-clock corrections must not make an expired and evicted ID valid
    // again. Anchor once, then advance only with the monotonic process clock.
    static CLOCK: std::sync::OnceLock<(u64, std::time::Instant)> = std::sync::OnceLock::new();
    let (base, started) = CLOCK.get_or_init(|| {
        let base = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock is after the Unix epoch")
            .as_millis()
            .try_into()
            .expect("Unix milliseconds fit in u64");
        (base, std::time::Instant::now())
    });
    base.saturating_add(started.elapsed().as_millis() as u64)
}

#[cfg(test)]
mod tests;
