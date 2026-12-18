//! Invites (P6-01): codes that make an account, or grant a portable
//! identity access (P7-05), kept by their hash.
//!
//! Redeeming one uses it up and makes its user in one transaction, the
//! use taken first: of two redemptions of an invite's last use, one makes
//! its user and the other finds none left. A redemption that makes no
//! user (a taken username) gives its use back, as it never took it.

use std::fmt;
use std::str::FromStr;

use spoolframe_protocol::PortableUserId;
use spoolframe_types::{Platform, Role};
use sqlx::Row;
use uuid::Uuid;

use super::users::{
    LocalUserId, UserError, add_password, display_name, insert_user, normalize_username, role,
    stored,
};
use super::{Store, StoreError};

/// What redeeming an invite does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InviteKind {
    /// Makes a user on this server.
    CreateUser,
    /// Grants a portable identity access here (P7-05): no account is
    /// made.
    PortableAccount,
    /// Pairs another server with this one (P8).
    Federation,
}

impl InviteKind {
    /// Whether it makes an account here: only then is its role chosen,
    /// and its holder relays as the owner's (P6-08).
    pub fn makes_account(self) -> bool {
        self == InviteKind::CreateUser
    }

    /// The role an invite of this kind gives, from the one asked for: a
    /// consumer's when none is. A `portable-account` invite grants only a
    /// consumer's (P7-05); a `federation` one pairs a server, and a role
    /// would say otherwise (P8-01). `Err` says why the role asked for is
    /// not one.
    pub fn resolve_role(self, asked: Option<Role>) -> Result<Role, &'static str> {
        match (self, asked) {
            (InviteKind::Federation, Some(_)) => {
                Err("a federation invite pairs a server: leave the role out")
            }
            (_, Some(Role::Unknown)) => Err("use admin or consumer"),
            (InviteKind::PortableAccount, Some(role)) if role != Role::Consumer => {
                Err("a portable-account invite grants watching only: leave the role out")
            }
            (_, asked) => Ok(asked.unwrap_or(Role::Consumer)),
        }
    }

    /// Every kind.
    pub const ALL: [InviteKind; 3] = [
        InviteKind::CreateUser,
        InviteKind::PortableAccount,
        InviteKind::Federation,
    ];

    /// Whether redeeming it pairs a server (P8-01): its lookup tells the
    /// key it pairs with, to compare fingerprints.
    pub fn pairs_server(self) -> bool {
        self == InviteKind::Federation
    }

    /// The name in the database and on the admin API.
    pub fn as_str(self) -> &'static str {
        match self {
            InviteKind::CreateUser => "create-user",
            InviteKind::PortableAccount => "portable-account",
            InviteKind::Federation => "federation",
        }
    }
}

/// The client protocol's kind as kept: one this build does not know is
/// not one.
impl TryFrom<spoolframe_protocol::invite_admin::InviteKind> for InviteKind {
    type Error = ();

    fn try_from(kind: spoolframe_protocol::invite_admin::InviteKind) -> Result<Self, ()> {
        use spoolframe_protocol::invite_admin::InviteKind as Wire;
        match kind {
            Wire::CreateUser => Ok(InviteKind::CreateUser),
            Wire::PortableAccount => Ok(InviteKind::PortableAccount),
            Wire::Federation => Ok(InviteKind::Federation),
            _ => Err(()),
        }
    }
}

impl From<InviteKind> for spoolframe_protocol::invite_admin::InviteKind {
    fn from(kind: InviteKind) -> Self {
        match kind {
            InviteKind::CreateUser => Self::CreateUser,
            InviteKind::PortableAccount => Self::PortableAccount,
            InviteKind::Federation => Self::Federation,
        }
    }
}

impl From<spoolframe_admin_api::InviteKind> for InviteKind {
    fn from(kind: spoolframe_admin_api::InviteKind) -> Self {
        use spoolframe_admin_api::InviteKind as Api;
        match kind {
            Api::CreateUser => InviteKind::CreateUser,
            Api::PortableAccount => InviteKind::PortableAccount,
            Api::Federation => InviteKind::Federation,
        }
    }
}

impl From<InviteKind> for spoolframe_admin_api::InviteKind {
    fn from(kind: InviteKind) -> Self {
        match kind {
            InviteKind::CreateUser => Self::CreateUser,
            InviteKind::PortableAccount => Self::PortableAccount,
            InviteKind::Federation => Self::Federation,
        }
    }
}

impl fmt::Display for InviteKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for InviteKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "create-user" => Ok(InviteKind::CreateUser),
            "portable-account" => Ok(InviteKind::PortableAccount),
            "federation" => Ok(InviteKind::Federation),
            other => Err(format!(
                "no invite kind {other:?}: create-user, portable-account or federation"
            )),
        }
    }
}

/// Where an invite was made (PX-44).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InviteOrigin {
    /// The web UI's admin pages; every invite from before PX-44 but the
    /// CLI's.
    Web,
    /// `spoolframe-server invite create`.
    Cli,
    /// An app, on the device whose `Hello` gave its name and platform.
    Device {
        endpoint_id: spoolframe_protocol_types::EndpointKey,
        name: Option<String>,
        platform: Platform,
    },
}

impl InviteOrigin {
    /// Its name in the database.
    fn as_str(&self) -> &'static str {
        match self {
            InviteOrigin::Web => "web",
            InviteOrigin::Cli => "cli",
            InviteOrigin::Device { .. } => "device",
        }
    }
}

/// An invite to make: everything but its id and when it was made.
#[derive(Debug, Clone, Copy)]
pub struct NewInvite<'a> {
    pub kind: InviteKind,
    /// The BLAKE3 hash of its code, hex.
    pub capability_hash: &'a str,
    pub role: Role,
    pub note: Option<&'a str>,
    pub uses: u32,
    /// Unix seconds.
    pub expires_at: i64,
    pub created_by: &'a str,
    pub origin: &'a InviteOrigin,
}

/// An invite as the admin sees it: never its code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteRecord {
    pub id: spoolframe_protocol_types::InviteId,
    pub kind: InviteKind,
    pub role: Role,
    pub note: Option<String>,
    pub uses: u32,
    pub uses_left: u32,
    pub expires_at: i64,
    pub created_by: String,
    /// `created_by`'s display name, if they are a user here who has one.
    pub created_by_display_name: Option<String>,
    pub created_at: i64,
    pub origin: InviteOrigin,
}

#[derive(Debug, thiserror::Error)]
pub enum InviteError {
    /// A kind this server does not make now: `federation` while
    /// `experimental.federation` is off (P8-01).
    #[error(
        "{0} invites are experimental: this server makes them only with \
         experimental.federation on"
    )]
    NotYet(InviteKind),
    #[error("no live invite {0:?}")]
    NoSuchInvite(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Where an invite stands, by its code's hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InviteState {
    /// No invite has that code, or it was revoked: the same to a caller.
    Invalid,
    Expired,
    Exhausted,
    /// It can be redeemed now: it is of `kind`, and a `create-user` one
    /// makes a user with `role`.
    Usable {
        kind: InviteKind,
        role: Role,
    },
}

/// What an invite's code is, as a lookup tells it before joining: unlike
/// [`InviteState`], a revoked invite is told apart from no invite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InviteLookup {
    NoMatch,
    Revoked,
    /// It expired at `at`, Unix seconds.
    Expired {
        at: i64,
    },
    Exhausted,
    Usable {
        kind: InviteKind,
        role: Role,
        /// Unix seconds.
        expires_at: i64,
        /// The display name of the user who made it, if they are one
        /// here who has one.
        inviter: Option<String>,
    },
}

/// What a portable-account redemption did (P7-05).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortableRedeemed {
    /// The grant was made, and a use taken.
    Granted,
    /// The identity had a grant here already: nothing changed, and the
    /// invite keeps its use.
    AlreadyGranted,
    /// Nothing was made: the invite is not usable (or of another kind),
    /// as this says.
    Refused(InviteState),
}

/// What a redemption did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Redeemed {
    /// The user was made, with the invite's role, and a use taken.
    User { id: LocalUserId, role: Role },
    /// Nothing was made: the invite is not usable, as this says.
    Refused(InviteState),
    /// Nothing was made, and the invite keeps its use.
    UsernameTaken,
}

fn origin(row: &sqlx::sqlite::SqliteRow) -> Result<InviteOrigin, sqlx::Error> {
    let origin: String = row.try_get("origin")?;
    Ok(match origin.as_str() {
        "cli" => InviteOrigin::Cli,
        // Nothing in the schema holds a device's endpoint NOT NULL (0022
        // added the column to a table SQLite cannot add a CHECK to): a
        // row without one is refused, not listed as made on a device
        // with no endpoint.
        "device" => InviteOrigin::Device {
            endpoint_id: row
                .try_get::<Option<spoolframe_protocol_types::EndpointKey>, _>("origin_endpoint_id")?
                .ok_or_else(|| sqlx::Error::ColumnDecode {
                    index: "origin_endpoint_id".into(),
                    source: "an invite made on a device has no endpoint".into(),
                })?,
            name: row.try_get("origin_device_name")?,
            platform: row
                .try_get::<Option<String>, _>("origin_platform")?
                .map_or(Platform::Unknown, |p| Platform::from_name(&p)),
        },
        _ => InviteOrigin::Web,
    })
}

fn record(row: &sqlx::sqlite::SqliteRow) -> Result<InviteRecord, sqlx::Error> {
    let kind: String = row.try_get("kind")?;
    Ok(InviteRecord {
        id: row.try_get("id")?,
        kind: kind
            .parse()
            .map_err(|e: String| sqlx::Error::Decode(e.into()))?,
        role: role(row.try_get("role")?),
        note: row.try_get("note")?,
        uses: row.try_get("uses")?,
        uses_left: row.try_get("uses_left")?,
        expires_at: row.try_get("expires_at")?,
        created_by: row.try_get("created_by")?,
        created_by_display_name: row.try_get("created_by_display_name")?,
        created_at: row.try_get("created_at")?,
        origin: origin(row)?,
    })
}

impl Store {
    /// Keep a new invite. Whether its kind may be made here is the
    /// caller's (`spoolframe_session::invites::create`): a `federation` one only while
    /// `experimental.federation` is on (P8-01).
    pub async fn create_invite(&self, invite: NewInvite<'_>) -> Result<InviteRecord, InviteError> {
        let now = self.now();
        let id = Uuid::now_v7().hyphenated().to_string();
        let (endpoint_id, device_name, platform) = match invite.origin {
            InviteOrigin::Device {
                endpoint_id,
                name,
                platform,
            } => (Some(endpoint_id), name.as_deref(), Some(platform.as_str())),
            InviteOrigin::Web | InviteOrigin::Cli => (None, None, None),
        };
        sqlx::query(
            "INSERT INTO invites (id, kind, capability_hash, role, note, uses, uses_left, \
                                  expires_at, created_by, created_at, origin, \
                                  origin_endpoint_id, origin_device_name, origin_platform) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        )
        .bind(&id)
        .bind(invite.kind.as_str())
        .bind(invite.capability_hash)
        .bind(stored(invite.role))
        .bind(invite.note)
        .bind(invite.uses)
        .bind(invite.expires_at)
        .bind(invite.created_by)
        .bind(now)
        .bind(invite.origin.as_str())
        .bind(endpoint_id)
        .bind(device_name)
        .bind(platform)
        .execute(&self.pool)
        .await?;
        let created_by_display_name: Option<String> =
            sqlx::query_scalar("SELECT display_name FROM users WHERE username = ?1")
                .bind(invite.created_by)
                .fetch_optional(&self.pool)
                .await?
                .flatten();
        Ok(InviteRecord {
            id: spoolframe_protocol::InviteId::from(id),
            kind: invite.kind,
            role: invite.role,
            note: invite.note.map(str::to_owned),
            uses: invite.uses,
            uses_left: invite.uses,
            expires_at: invite.expires_at,
            created_by: invite.created_by.to_owned(),
            created_by_display_name,
            created_at: now,
            origin: invite.origin.clone(),
        })
    }

    /// The invites that can still make an account, newest first: not
    /// revoked, not expired, not used up.
    pub async fn live_invites(&self) -> Result<Vec<InviteRecord>, StoreError> {
        // With the display name of the user who made each, if they are
        // one here (usernames are kept lowercased, as `created_by` is).
        let rows = sqlx::query(
            "SELECT invites.id, invites.kind, invites.role, invites.note, invites.uses, \
                    invites.uses_left, invites.expires_at, invites.created_by, \
                    u.display_name AS created_by_display_name, invites.created_at, \
                    invites.origin, invites.origin_endpoint_id, invites.origin_device_name, \
                    invites.origin_platform \
             FROM invites LEFT JOIN users u ON u.username = invites.created_by \
             WHERE invites.revoked_at IS NULL AND invites.expires_at > ?1 \
               AND invites.uses_left > 0 \
             ORDER BY invites.created_at DESC, invites.id DESC",
        )
        .bind(self.now())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(record).collect::<Result<_, _>>()?)
    }

    /// The invites that can still be redeemed, as their codes' hashes and
    /// their kinds: what an invite holder's token is checked against
    /// (P6-08). Every kind, as the relay carries the holder of each.
    pub async fn live_invite_hashes(&self) -> Result<Vec<(String, InviteKind)>, StoreError> {
        let rows = sqlx::query(
            "SELECT capability_hash, kind FROM invites \
             WHERE revoked_at IS NULL AND expires_at > ?1 AND uses_left > 0",
        )
        .bind(self.now())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|row| {
                let kind: String = row.try_get("kind")?;
                Ok((
                    row.try_get("capability_hash")?,
                    kind.parse()
                        .map_err(|e: String| sqlx::Error::Decode(e.into()))?,
                ))
            })
            .collect::<Result<_, sqlx::Error>>()?)
    }

    /// Revoke invite `id`: its unused code stops working. The accounts it
    /// made stay. [`InviteError::NoSuchInvite`] for one that is not live.
    pub async fn revoke_invite(
        &self,
        id: &spoolframe_protocol_types::InviteId,
    ) -> Result<(), InviteError> {
        let revoked = sqlx::query(
            "UPDATE invites SET revoked_at = ?2 \
             WHERE id = ?1 AND revoked_at IS NULL AND expires_at > ?2 AND uses_left > 0",
        )
        .bind(id)
        .bind(self.now())
        .execute(&self.pool)
        .await?;
        if revoked.rows_affected() == 0 {
            return Err(InviteError::NoSuchInvite(id.to_owned().into_string()));
        }
        Ok(())
    }

    /// Where the invite whose code hashes to `capability_hash` stands now.
    pub async fn invite_state(&self, capability_hash: &str) -> Result<InviteState, StoreError> {
        Ok(state(
            &mut *self.pool.acquire().await?,
            capability_hash,
            self.now(),
        )
        .await?)
    }

    /// What the invite whose code hashes to `capability_hash` is now, as
    /// a lookup tells it. Reads only: no use is taken.
    pub async fn look_up_invite(&self, capability_hash: &str) -> Result<InviteLookup, StoreError> {
        // With the display name of the user who made it, as `live_invites`
        // reads it.
        let row = sqlx::query(
            "SELECT invites.kind, invites.role, invites.revoked_at IS NOT NULL AS revoked, \
                    invites.expires_at, invites.uses_left, u.display_name AS inviter \
             FROM invites LEFT JOIN users u ON u.username = invites.created_by \
             WHERE invites.capability_hash = ?1",
        )
        .bind(capability_hash)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(InviteLookup::NoMatch);
        };
        let kind: String = row.try_get("kind")?;
        // A kind this build does not know is no invite it can redeem, as
        // `state` has it.
        let Ok(kind) = kind.parse::<InviteKind>() else {
            return Ok(InviteLookup::NoMatch);
        };
        let revoked: bool = row.try_get("revoked")?;
        let expires_at: i64 = row.try_get("expires_at")?;
        let uses_left: i64 = row.try_get("uses_left")?;
        Ok(if revoked {
            InviteLookup::Revoked
        } else if expires_at <= self.now() {
            InviteLookup::Expired { at: expires_at }
        } else if uses_left <= 0 {
            InviteLookup::Exhausted
        } else {
            InviteLookup::Usable {
                kind,
                role: role(row.try_get("role")?),
                expires_at,
                inviter: row.try_get("inviter")?,
            }
        })
    }

    /// Make user `username` with the invite whose code hashes to
    /// `capability_hash`, and take one of its uses, in one transaction.
    /// `phc` is their password's hash.
    pub async fn redeem_invite(
        &self,
        capability_hash: &str,
        username: &str,
        display: Option<&str>,
        phc: &str,
    ) -> Result<Redeemed, UserError> {
        let name = normalize_username(username)?;
        let display = display_name(display)?;
        let now = self.now();
        let mut tx = self.begin_write().await?;
        let id = LocalUserId::generate();
        let role = match new_user(&mut tx, capability_hash, id, &name, display, now).await? {
            Ok(role) => role,
            Err(refused) => {
                tx.rollback().await?;
                return Ok(refused);
            }
        };
        add_password(&mut tx, id, phc, now).await?;
        tx.commit().await?;
        Ok(Redeemed::User { id, role })
    }

    /// Make the account `made` names with its invite and its app passkey
    /// (feature `spoolframe:october-2026`), and take one of the invite's
    /// uses, in one transaction, as [`Store::redeem_invite`] does: the
    /// passkey is the account's one way to sign in, with no password.
    pub async fn redeem_invite_with_passkey(
        &self,
        made: &InvitePasskey,
    ) -> Result<Redeemed, UserError> {
        let name = normalize_username(&made.username)?;
        let display = display_name(made.display_name.as_deref())?;
        let now = self.now();
        let mut tx = self.begin_write().await?;
        let role = match new_user(&mut tx, &made.code_hash, made.user, &name, display, now).await? {
            Ok(role) => role,
            Err(refused) => {
                tx.rollback().await?;
                return Ok(refused);
            }
        };
        let passkey = super::passkeys::NewPasskey {
            handle: &made.handle,
            credential_id: &made.credential_id,
            name: &made.name,
            credential: &made.credential,
            rp_id: &made.rp_id,
        };
        super::passkeys::insert_passkey_in(&mut tx, made.user, passkey, now).await?;
        tx.commit().await?;
        Ok(Redeemed::User {
            id: made.user,
            role,
        })
    }
}

impl Store {
    /// Grant portable user `portable` access here, called `display`, with
    /// the `portable-account` invite whose code hashes to
    /// `capability_hash`, and take one of its uses, in one transaction.
    /// Someone granted here already keeps their grant, and the invite its
    /// use. Someone whose grant was revoked is let back only by an invite
    /// made after the revocation: an older one is
    /// [`InviteState::Invalid`] to them, and keeps its use.
    ///
    /// The use is taken first: a write, so the transaction holds the
    /// database's write lock from its first statement, and a redemption
    /// racing it waits, then sees what it left, rather than failing.
    pub async fn redeem_portable_invite(
        &self,
        capability_hash: &str,
        portable: PortableUserId,
        display: Option<&str>,
    ) -> Result<PortableRedeemed, StoreError> {
        let now = self.now();
        let id = portable.to_string();
        let mut tx = self.begin_write().await?;
        let taken =
            match take_use(&mut tx, capability_hash, InviteKind::PortableAccount, now).await? {
                Ok(taken) => taken,
                Err(refused) => {
                    tx.rollback().await?;
                    return Ok(PortableRedeemed::Refused(refused));
                }
            };
        let (invite_id, created_at) = (taken.id, taken.created_at);
        let grant: Option<Option<i64>> = sqlx::query_scalar(
            "SELECT revoked_at FROM portable_grants WHERE portable_user_id = ?1",
        )
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await?;
        match grant {
            Some(None) => {
                tx.rollback().await?;
                return Ok(PortableRedeemed::AlreadyGranted);
            }
            Some(Some(revoked_at)) if created_at <= revoked_at => {
                tx.rollback().await?;
                return Ok(PortableRedeemed::Refused(InviteState::Invalid));
            }
            _ => {}
        }
        let granted = super::grants::upsert_grant(
            &mut *tx,
            &id,
            display,
            now,
            Some(&spoolframe_protocol::InviteId::from(invite_id)),
        )
        .await?;
        if granted == 0 {
            tx.rollback().await?;
            return Ok(PortableRedeemed::AlreadyGranted);
        }
        tx.commit().await?;
        Ok(PortableRedeemed::Granted)
    }
}

/// One use taken of a live invite, and what its redemption needs of it.
#[derive(Debug)]
pub(super) struct TakenUse {
    pub(super) id: String,
    pub(super) role: Role,
    pub(super) created_by: String,
    /// Unix seconds.
    pub(super) created_at: i64,
}

/// Take one use of the live invite of `kind` whose code hashes to
/// `capability_hash`, on `conn`, at `now`: what every redemption does
/// first, in its own transaction. A write, so the transaction holds the
/// write lock from here, and a redemption racing it waits, then sees what
/// it left. `Err` with where the invite stands ([`state`]) when no use
/// was taken; the caller rolls back.
/// What redeeming a `create-user` invite begins with, in `tx`: one of
/// the invite whose code hashes to `capability_hash` taken, then user `id`
/// made with its role. The use is taken first: a write, so a second
/// redemption waits for this one's transaction and then sees what it
/// left. `Err` is the outcome, and the caller rolls `tx` back.
async fn new_user(
    tx: &mut sqlx::SqliteConnection,
    capability_hash: &str,
    id: LocalUserId,
    name: &str,
    display: Option<&str>,
    now: i64,
) -> Result<Result<Role, Redeemed>, UserError> {
    let taken = match take_use(tx, capability_hash, InviteKind::CreateUser, now).await? {
        Ok(taken) => taken,
        Err(refused) => return Ok(Err(Redeemed::Refused(refused))),
    };
    if !insert_user(tx, id, name, display, taken.role, now).await? {
        return Ok(Err(Redeemed::UsernameTaken));
    }
    Ok(Ok(taken.role))
}

pub(super) async fn take_use(
    conn: &mut sqlx::SqliteConnection,
    capability_hash: &str,
    kind: InviteKind,
    now: i64,
) -> Result<Result<TakenUse, InviteState>, sqlx::Error> {
    let taken = sqlx::query(
        "UPDATE invites SET uses_left = uses_left - 1 \
         WHERE capability_hash = ?1 AND kind = ?2 AND revoked_at IS NULL \
           AND expires_at > ?3 AND uses_left > 0 \
         RETURNING id, role, created_by, created_at",
    )
    .bind(capability_hash)
    .bind(kind.as_str())
    .bind(now)
    .fetch_optional(&mut *conn)
    .await?;
    match taken {
        Some(row) => Ok(Ok(TakenUse {
            id: row.try_get("id")?,
            role: role(row.try_get("role")?),
            created_by: row.try_get("created_by")?,
            created_at: row.try_get("created_at")?,
        })),
        None => Ok(Err(state(conn, capability_hash, now).await?)),
    }
}

/// Where the invite whose code hashes to `capability_hash` stands at
/// `now`, read on `conn`. A revoked one is [`InviteState::Invalid`], as
/// no invite is.
pub(super) async fn state(
    conn: &mut sqlx::SqliteConnection,
    capability_hash: &str,
    now: i64,
) -> Result<InviteState, sqlx::Error> {
    let row = sqlx::query(
        "SELECT kind, role, revoked_at IS NOT NULL AS revoked, expires_at, uses_left \
         FROM invites WHERE capability_hash = ?1",
    )
    .bind(capability_hash)
    .fetch_optional(conn)
    .await?;
    let Some(row) = row else {
        return Ok(InviteState::Invalid);
    };
    let kind: String = row.try_get("kind")?;
    let revoked: bool = row.try_get("revoked")?;
    let expires_at: i64 = row.try_get("expires_at")?;
    let uses_left: i64 = row.try_get("uses_left")?;
    let Ok(kind) = kind.parse::<InviteKind>() else {
        return Ok(InviteState::Invalid);
    };
    Ok(if revoked {
        InviteState::Invalid
    } else if expires_at <= now {
        InviteState::Expired
    } else if uses_left <= 0 {
        InviteState::Exhausted
    } else {
        InviteState::Usable {
            kind,
            role: role(row.try_get("role")?),
        }
    })
}

/// An account to make with an invite and its passkey, made and verified
/// (`spoolframe_session::app_passkeys::AppPasskeys::finish_invite_registration`):
/// what [`Store::redeem_invite_with_passkey`] keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvitePasskey {
    /// The invite's code's hash.
    pub code_hash: String,
    /// The id the account is made with: chosen at the beginning.
    pub user: LocalUserId,
    pub username: String,
    pub display_name: Option<String>,
    /// The WebAuthn user handle the passkey was made with.
    pub handle: String,
    pub credential_id: spoolframe_protocol_types::CredentialId,
    /// The credential, as JSON.
    pub credential: String,
    /// As [`passkey_name`](super::passkeys::passkey_name) gives it.
    pub name: String,
    pub rp_id: String,
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::{TestStore, test_store};
    use super::*;

    const DAY: i64 = 24 * 3600;

    /// Every kind crosses each conversion and comes back, under the one
    /// name the database, the admin API and the client protocol share.
    #[test]
    fn every_kind_round_trips_through_each_conversion() {
        use spoolframe_admin_api::InviteKind as Api;
        use spoolframe_protocol::invite_admin::InviteKind as Wire;
        for kind in InviteKind::ALL {
            assert_eq!(kind.as_str().parse::<InviteKind>(), Ok(kind));
            let wire = Wire::from(kind);
            assert_eq!(InviteKind::try_from(wire), Ok(kind));
            assert_eq!(serde_json::to_value(wire).unwrap(), kind.as_str());
            let api = Api::from(kind);
            assert_eq!(InviteKind::from(api), kind);
            assert_eq!(serde_json::to_value(api).unwrap(), kind.as_str());
        }
        assert_eq!(InviteKind::try_from(Wire::Unknown), Err(()));
    }

    /// Each kind's role rule: chosen for an account, a consumer's only for
    /// a portable user, none for a server.
    #[test]
    fn the_kind_says_which_role_an_invite_gives() {
        use InviteKind::*;
        assert_eq!(CreateUser.resolve_role(None), Ok(Role::Consumer));
        assert_eq!(CreateUser.resolve_role(Some(Role::Admin)), Ok(Role::Admin));
        assert!(CreateUser.resolve_role(Some(Role::Unknown)).is_err());
        assert_eq!(
            PortableAccount.resolve_role(Some(Role::Consumer)),
            Ok(Role::Consumer)
        );
        assert!(PortableAccount.resolve_role(Some(Role::Admin)).is_err());
        assert_eq!(Federation.resolve_role(None), Ok(Role::Consumer));
        assert!(
            Federation
                .resolve_role(Some(Role::Consumer))
                .unwrap_err()
                .contains("federation")
        );
        assert!(CreateUser.makes_account());
        assert!(!PortableAccount.makes_account() && !Federation.makes_account());
    }

    fn new_invite<'a>(store: &Store, hash: &'a str, uses: u32) -> NewInvite<'a> {
        NewInvite {
            kind: InviteKind::CreateUser,
            capability_hash: hash,
            role: Role::Consumer,
            note: Some("Mum's iPad"),
            uses,
            expires_at: store.now() + 7 * DAY,
            created_by: "root",
            origin: &InviteOrigin::Web,
        }
    }

    async fn store_with(test: &str, hash: &str, uses: u32) -> TestStore {
        let store = test_store(test).await;
        store
            .create_invite(new_invite(&store, hash, uses))
            .await
            .unwrap();
        store
    }

    async fn redeem(store: &Store, hash: &str, username: &str) -> Redeemed {
        store
            .redeem_invite(hash, username, Some("Someone"), "$argon2id$x")
            .await
            .unwrap()
    }

    /// An invite made on a device whose row lost its endpoint is an
    /// error, not one made on a device with the endpoint "".
    #[tokio::test]
    async fn a_device_invite_with_no_endpoint_is_refused() {
        let store = store_with("invite-device-no-endpoint", "h1", 1).await;
        sqlx::query("UPDATE invites SET origin = 'device', origin_endpoint_id = NULL")
            .execute(&store.pool)
            .await
            .unwrap();
        let e = store.live_invites().await.unwrap_err();
        assert!(e.to_string().contains("origin_endpoint_id"), "{e}");
    }

    #[tokio::test]
    async fn a_new_invite_is_listed_with_its_uses_and_who_made_it() {
        let store = store_with("invite-listed", "h1", 4).await;
        let listed = store.live_invites().await.unwrap();
        assert_eq!(listed.len(), 1);
        let invite = &listed[0];
        assert_eq!(invite.kind, InviteKind::CreateUser);
        assert_eq!(invite.role, Role::Consumer);
        assert_eq!(invite.note.as_deref(), Some("Mum's iPad"));
        assert_eq!((invite.uses, invite.uses_left), (4, 4));
        assert_eq!(invite.created_by, "root");
        // Made a moment before: a second may have turned since.
        let expected = store.now() + 7 * DAY;
        assert!(
            (expected - 1..=expected).contains(&invite.expires_at),
            "expires {} for {expected}",
            invite.expires_at
        );
    }

    #[tokio::test]
    async fn redeeming_makes_the_user_with_the_invite_s_role_and_takes_a_use() {
        let store = test_store("invite-redeem").await;
        store
            .create_invite(NewInvite {
                role: Role::Admin,
                ..new_invite(&store, "h1", 2)
            })
            .await
            .unwrap();
        let Redeemed::User { id, role } = redeem(&store, "h1", "Mum").await else {
            panic!("no user made");
        };
        assert_eq!(role, Role::Admin);
        let user = store.user_by_id(id).await.unwrap().unwrap();
        assert_eq!(user.username, "mum");
        assert_eq!(user.display_name.as_deref(), Some("Someone"));
        assert_eq!(user.role, Role::Admin);
        assert!(user.has_password);
        assert_eq!(store.live_invites().await.unwrap()[0].uses_left, 1);
    }

    /// The ticket's race: two redemptions of the last use at once.
    #[tokio::test]
    async fn the_last_use_redeemed_twice_at_once_makes_exactly_one_user() {
        let store = store_with("invite-race", "h1", 1).await;
        let (a, b) = tokio::join!(redeem(&store, "h1", "anna"), redeem(&store, "h1", "bob"));
        let made = [a, b]
            .iter()
            .filter(|r| matches!(r, Redeemed::User { .. }))
            .count();
        assert_eq!(made, 1, "{a:?} {b:?}");
        assert!(
            [a, b].contains(&Redeemed::Refused(InviteState::Exhausted)),
            "{a:?} {b:?}"
        );
        assert_eq!(store.user_count().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn a_used_up_invite_is_exhausted_and_leaves_the_list() {
        let store = store_with("invite-used-up", "h1", 1).await;
        assert!(matches!(
            redeem(&store, "h1", "anna").await,
            Redeemed::User { .. }
        ));
        assert_eq!(
            redeem(&store, "h1", "bob").await,
            Redeemed::Refused(InviteState::Exhausted)
        );
        assert_eq!(
            store.invite_state("h1").await.unwrap(),
            InviteState::Exhausted
        );
        assert!(store.live_invites().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_expired_invite_makes_no_one_and_leaves_the_list() {
        let store = test_store("invite-expired").await;
        store
            .create_invite(NewInvite {
                expires_at: store.now() - 1,
                ..new_invite(&store, "h1", 1)
            })
            .await
            .unwrap();
        assert_eq!(
            redeem(&store, "h1", "anna").await,
            Redeemed::Refused(InviteState::Expired)
        );
        assert_eq!(store.user_count().await.unwrap(), 0);
        assert!(store.live_invites().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_revoked_invite_is_as_invalid_as_no_invite() {
        let store = store_with("invite-revoked", "h1", 3).await;
        let id = store.live_invites().await.unwrap()[0].id.clone();
        store.revoke_invite(&id).await.unwrap();
        for hash in ["h1", "no-such-hash"] {
            assert_eq!(
                redeem(&store, hash, "anna").await,
                Redeemed::Refused(InviteState::Invalid),
                "{hash}"
            );
            assert_eq!(
                store.invite_state(hash).await.unwrap(),
                InviteState::Invalid
            );
        }
        assert_eq!(store.user_count().await.unwrap(), 0);
        assert!(store.live_invites().await.unwrap().is_empty());
        assert!(matches!(
            store.revoke_invite(&id).await,
            Err(InviteError::NoSuchInvite(_))
        ));
    }

    #[tokio::test]
    async fn a_taken_username_makes_no_one_and_keeps_the_use() {
        let store = store_with("invite-taken", "h1", 1).await;
        store
            .add_user("anna", None, "$argon2id$x", Role::Consumer)
            .await
            .unwrap();
        assert_eq!(redeem(&store, "h1", "Anna").await, Redeemed::UsernameTaken);
        assert_eq!(store.live_invites().await.unwrap()[0].uses_left, 1);
        assert_eq!(store.user_count().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn an_invalid_username_keeps_the_use() {
        let store = store_with("invite-bad-name", "h1", 1).await;
        assert!(matches!(
            store
                .redeem_invite("h1", "not a name!", None, "$argon2id$x")
                .await,
            Err(UserError::InvalidUsername(_))
        ));
        assert_eq!(store.live_invites().await.unwrap()[0].uses_left, 1);
    }

    /// P8-01: a `federation` invite is kept as any other (whether one may
    /// be made is `crate::invites::create`'s), redeemed only by pairing.
    #[tokio::test]
    async fn a_federation_invite_is_kept_and_makes_no_user() {
        let store = test_store("invite-kinds").await;
        store
            .create_invite(NewInvite {
                kind: InviteKind::Federation,
                ..new_invite(&store, "h1", 1)
            })
            .await
            .unwrap();
        assert_eq!(
            store.live_invites().await.unwrap()[0].kind,
            InviteKind::Federation
        );
        assert_eq!(
            redeem(&store, "h1", "anna").await,
            Redeemed::Refused(InviteState::Usable {
                kind: InviteKind::Federation,
                role: Role::Consumer
            })
        );
        assert_eq!(store.user_count().await.unwrap(), 0);
        assert_eq!(store.live_invites().await.unwrap()[0].uses_left, 1);
    }

    async fn portable_store(test: &str, uses: u32) -> TestStore {
        let store = test_store(test).await;
        store
            .create_invite(NewInvite {
                kind: InviteKind::PortableAccount,
                ..new_invite(&store, "p1", uses)
            })
            .await
            .unwrap();
        store
    }

    /// P7-05: a grant, a use taken, and no user made.
    #[tokio::test]
    async fn a_portable_invite_grants_and_makes_no_user() {
        use crate::store::test_helpers::portable::user;
        let store = portable_store("invite-portable", 2).await;
        assert_eq!(
            store
                .redeem_portable_invite("p1", user(7), Some("Sam"))
                .await
                .unwrap(),
            PortableRedeemed::Granted
        );
        let grant = store.grant_of(user(7)).await.unwrap().unwrap();
        assert_eq!(grant.display_name.as_deref(), Some("Sam"));
        let invite = &store.live_invites().await.unwrap()[0];
        assert_eq!(
            grant
                .invite_id
                .as_ref()
                .map(spoolframe_protocol_types::InviteId::as_str),
            Some(invite.id.as_str())
        );
        assert_eq!(invite.uses_left, 1);
        assert_eq!(store.user_count().await.unwrap(), 0);
        // Again: nothing changes, and the use is kept.
        assert_eq!(
            store
                .redeem_portable_invite("p1", user(7), Some("Other"))
                .await
                .unwrap(),
            PortableRedeemed::AlreadyGranted
        );
        assert_eq!(store.live_invites().await.unwrap()[0].uses_left, 1);
        // The last use, then none.
        store
            .redeem_portable_invite("p1", user(8), None)
            .await
            .unwrap();
        assert_eq!(
            store
                .redeem_portable_invite("p1", user(9), None)
                .await
                .unwrap(),
            PortableRedeemed::Refused(InviteState::Exhausted)
        );
    }

    /// P7-05 review: a revoked guest is let back only by an invite made
    /// after the revocation; an older one keeps its use.
    #[tokio::test]
    async fn a_revoked_guest_needs_an_invite_made_after_the_revocation() {
        use crate::store::test_helpers::portable::user;
        let store = portable_store("invite-portable-tombstone", 3).await;
        store
            .redeem_portable_invite("p1", user(7), None)
            .await
            .unwrap();
        store.clock().advance(std::time::Duration::from_secs(5));
        assert!(store.revoke_grant(user(7)).await.unwrap());
        assert_eq!(
            store
                .redeem_portable_invite("p1", user(7), None)
                .await
                .unwrap(),
            PortableRedeemed::Refused(InviteState::Invalid)
        );
        assert_eq!(store.live_invites().await.unwrap()[0].uses_left, 2);
        // Another identity still redeems the old invite.
        assert_eq!(
            store
                .redeem_portable_invite("p1", user(8), None)
                .await
                .unwrap(),
            PortableRedeemed::Granted
        );
        store.clock().advance(std::time::Duration::from_secs(5));
        store
            .create_invite(NewInvite {
                kind: InviteKind::PortableAccount,
                ..new_invite(&store, "p2", 1)
            })
            .await
            .unwrap();
        assert_eq!(
            store
                .redeem_portable_invite("p2", user(7), None)
                .await
                .unwrap(),
            PortableRedeemed::Granted
        );
        assert!(store.grant_of(user(7)).await.unwrap().is_some());
    }

    /// Neither kind's code redeems the other way, and neither use goes.
    #[tokio::test]
    async fn a_code_redeems_only_as_its_kind() {
        use crate::store::test_helpers::portable::user;
        let store = portable_store("invite-wrong-kind", 1).await;
        store
            .create_invite(new_invite(&store, "h1", 1))
            .await
            .unwrap();
        assert_eq!(
            redeem(&store, "p1", "anna").await,
            Redeemed::Refused(InviteState::Usable {
                kind: InviteKind::PortableAccount,
                role: Role::Consumer
            })
        );
        assert!(matches!(
            store
                .redeem_portable_invite("h1", user(7), None)
                .await
                .unwrap(),
            PortableRedeemed::Refused(InviteState::Usable {
                kind: InviteKind::CreateUser,
                ..
            })
        ));
        assert!(
            store
                .live_invites()
                .await
                .unwrap()
                .iter()
                .all(|i| i.uses_left == 1)
        );
        assert_eq!(store.user_count().await.unwrap(), 0);
        assert!(store.grants().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_looked_up_invite_says_its_kind_role_expiry_and_who_made_it() {
        let store = test_store("invite-lookup-usable").await;
        store
            .add_user("root", Some("Andrey"), "$argon2id$x", Role::Admin)
            .await
            .unwrap();
        let made = store
            .create_invite(NewInvite {
                role: Role::Admin,
                ..new_invite(&store, "h1", 2)
            })
            .await
            .unwrap();
        assert_eq!(
            store.look_up_invite("h1").await.unwrap(),
            InviteLookup::Usable {
                kind: InviteKind::CreateUser,
                role: Role::Admin,
                expires_at: made.expires_at,
                inviter: Some("Andrey".into()),
            }
        );
    }

    /// Only a display name is told: a username is a sign-in name, and the
    /// asker has no session.
    #[tokio::test]
    async fn an_inviter_without_a_display_name_or_account_is_not_named() {
        let store = test_store("invite-lookup-no-name").await;
        store
            .add_user("root", None, "$argon2id$x", Role::Admin)
            .await
            .unwrap();
        store
            .create_invite(new_invite(&store, "h1", 1))
            .await
            .unwrap();
        store
            .create_invite(NewInvite {
                created_by: "server CLI",
                origin: &InviteOrigin::Cli,
                ..new_invite(&store, "h2", 1)
            })
            .await
            .unwrap();
        for hash in ["h1", "h2"] {
            let InviteLookup::Usable { inviter, .. } = store.look_up_invite(hash).await.unwrap()
            else {
                panic!("{hash} is not usable");
            };
            assert_eq!(inviter, None, "{hash}");
        }
    }

    /// The lookup tells revoked from no invite at all; redeeming still
    /// does not ([`a_revoked_invite_is_as_invalid_as_no_invite`]).
    #[tokio::test]
    async fn a_lookup_tells_a_revoked_invite_from_no_invite() {
        let store = store_with("invite-lookup-revoked", "h1", 3).await;
        let id = store.live_invites().await.unwrap()[0].id.clone();
        store.revoke_invite(&id).await.unwrap();
        assert_eq!(
            store.look_up_invite("h1").await.unwrap(),
            InviteLookup::Revoked
        );
        assert_eq!(
            store.look_up_invite("no-such-hash").await.unwrap(),
            InviteLookup::NoMatch
        );
        assert_eq!(
            store.invite_state("h1").await.unwrap(),
            InviteState::Invalid
        );
    }

    #[tokio::test]
    async fn a_lookup_says_when_an_invite_expired_and_that_one_is_used_up() {
        let store = test_store("invite-lookup-expired").await;
        let at = store.now() - 1;
        store
            .create_invite(NewInvite {
                expires_at: at,
                ..new_invite(&store, "h1", 1)
            })
            .await
            .unwrap();
        assert_eq!(
            store.look_up_invite("h1").await.unwrap(),
            InviteLookup::Expired { at }
        );
        store
            .create_invite(new_invite(&store, "h2", 1))
            .await
            .unwrap();
        assert!(matches!(
            redeem(&store, "h2", "anna").await,
            Redeemed::User { .. }
        ));
        assert_eq!(
            store.look_up_invite("h2").await.unwrap(),
            InviteLookup::Exhausted
        );
    }

    #[tokio::test]
    async fn a_lookup_takes_no_use() {
        let store = store_with("invite-lookup-no-use", "h1", 1).await;
        for _ in 0..3 {
            store.look_up_invite("h1").await.unwrap();
        }
        assert_eq!(store.live_invites().await.unwrap()[0].uses_left, 1);
    }

    #[test]
    fn every_kind_reads_back_from_its_name() {
        for kind in [
            InviteKind::CreateUser,
            InviteKind::PortableAccount,
            InviteKind::Federation,
        ] {
            assert_eq!(kind.as_str().parse::<InviteKind>(), Ok(kind));
        }
        assert!("relay".parse::<InviteKind>().is_err());
    }
}
