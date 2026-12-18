//! Servers paired with this one (P8-01, ARCHITECTURE §26–§28): one row
//! per pair, on both sides, pinning the peer's endpoint key and server id
//! together.
//!
//! Redeeming a `federation` invite is the pairing: the use is taken and
//! the row made in one transaction, as a `create-user` invite makes its
//! user. Unpairing revokes the row and keeps it; a pair made again is a
//! new row. A known server id from a new key is held for the pair, with
//! at most [`MAX_HELD_KEYS`] others, until an admin confirms that key
//! (which moves the pin) or rejects it.

use sqlx::Row;
use uuid::Uuid;

use super::invites::{InviteKind, InviteState, take_use};
use super::{Store, StoreError};
use spoolframe_protocol::{EndpointKey, ServerId};

/// Which pair row, of every pair this server ever made: a pair made again
/// after an unpairing is a new row, and a new id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PeerId(String);

impl PeerId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for PeerId {
    fn from(id: String) -> Self {
        Self(id)
    }
}

impl From<PeerId> for String {
    fn from(id: PeerId) -> Self {
        id.0
    }
}

impl AsRef<str> for PeerId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl sqlx::Type<sqlx::Sqlite> for PeerId {
    fn type_info() -> sqlx::sqlite::SqliteTypeInfo {
        <String as sqlx::Type<sqlx::Sqlite>>::type_info()
    }

    fn compatible(ty: &sqlx::sqlite::SqliteTypeInfo) -> bool {
        <String as sqlx::Type<sqlx::Sqlite>>::compatible(ty)
    }
}

impl sqlx::Encode<'_, sqlx::Sqlite> for PeerId {
    fn encode_by_ref(
        &self,
        buf: &mut sqlx::sqlite::SqliteArgumentsBuffer,
    ) -> Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
        <&str as sqlx::Encode<sqlx::Sqlite>>::encode(self.0.as_str(), buf)
    }
}

impl<'r> sqlx::Decode<'r, sqlx::Sqlite> for PeerId {
    fn decode(value: sqlx::sqlite::SqliteValueRef<'r>) -> Result<Self, sqlx::error::BoxDynError> {
        Ok(Self(<String as sqlx::Decode<sqlx::Sqlite>>::decode(value)?))
    }
}

impl std::fmt::Display for PeerId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A paired server, as this one keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerRecord {
    pub id: PeerId,
    pub server_id: ServerId,
    /// The key its connections prove.
    pub endpoint_id: EndpointKey,
    /// What it called itself when the pair was made.
    pub display_name: String,
    /// What this server's admin calls it instead; `None` for none.
    pub alias: Option<String>,
    /// Whether its own Home row is shown to this server's users.
    pub home_row: bool,
    /// Where it may be dialled: `ip:port` hints.
    pub addrs: Vec<String>,
    /// Relay URLs it may be reached through: hints.
    pub relays: Vec<String>,
    /// Who paired it here: the invite's maker, or the admin who redeemed
    /// the other's invite.
    pub paired_by: String,
    /// The invite of this server's that made the pair; `None` where this
    /// server redeemed the other's.
    pub invite_id: Option<spoolframe_protocol_types::InviteId>,
    /// Unix seconds.
    pub paired_at: i64,
    pub revoked_at: Option<i64>,
}

impl PeerRecord {
    /// Not unpaired.
    pub fn live(&self) -> bool {
        self.revoked_at.is_none()
    }

    /// What this server shows it as: its alias, else what it called
    /// itself.
    pub fn name(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.display_name)
    }

    /// Whether `key` is the key this pair is pinned to (C8-01): what a
    /// connection to or from it is kept on.
    pub fn pinned_to(&self, key: &iroh::EndpointId) -> bool {
        self.endpoint_id == crate::identity::endpoint_key(key)
    }
}

/// A new key that said it is a paired server (P8-01's key rotation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldKey {
    pub endpoint_id: EndpointKey,
    /// When it first and last said so, Unix seconds. The last is written
    /// at most once per [`SEEN_EVERY`].
    pub first_seen: i64,
    pub last_seen: i64,
    /// When an admin rejected it: refused, not held, until
    /// [`REJECTED_FOR`] after.
    pub rejected_at: Option<i64>,
}

/// The most new keys held for one pair. A key past them is dropped,
/// never swapped in: what the admin is looking at cannot change under
/// them. A rejected key is not one of them: rejecting one frees its
/// place at once, so four keys a stranger had held, once rejected, keep
/// the pair's own new key out no longer (M8-06). The rejected are bounded
/// by the admin's own rejections.
pub const MAX_HELD_KEYS: i64 = 4;

/// A held key not seen for this long is forgotten, seconds.
pub const HELD_FOR: i64 = 7 * 86_400;

/// A rejected key is refused for this long, seconds; then it is
/// forgotten, and may be held again.
pub const REJECTED_FOR: i64 = 86_400;

/// A held key's `last_seen` is written at most this often, seconds: a key
/// that reconnects in a loop does not write each time.
pub const SEEN_EVERY: i64 = 3_600;

/// What saying hello did for a new key of a live pair's server id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyHold {
    /// Held now, for the first time.
    New,
    /// Held already: seen again.
    Held,
    /// Rejected by an admin within [`REJECTED_FOR`]: refused.
    Rejected,
    /// [`MAX_HELD_KEYS`] are kept for the pair already: dropped.
    Full,
    /// The pair is not live.
    NoPeer,
}

/// The new key a pair's admin said their server moves to, as this
/// server's admin entered it (M8-06): a key with its fingerprint is held
/// past [`MAX_HELD_KEYS`]. Kept for [`HELD_FOR`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedKey {
    /// In the form [`spoolframe_protocol::fingerprint::fingerprint`]
    /// writes it.
    pub fingerprint: String,
    /// Unix seconds.
    pub expected_at: i64,
    /// The admin who entered it.
    pub expected_by: String,
}

/// A pair to keep: everything but its id, who made it and when.
#[derive(Debug, Clone, Copy)]
pub struct NewPeer<'a> {
    pub server_id: &'a ServerId,
    pub endpoint_id: &'a EndpointKey,
    pub display_name: &'a str,
    pub addrs: &'a [String],
    pub relays: &'a [String],
}

#[derive(Debug, thiserror::Error)]
pub enum PeerError {
    /// The endpoint, or the server id, has a live pair already.
    #[error("that server is paired already")]
    AlreadyPaired,
    #[error("no paired server {0:?}")]
    NoSuchPeer(PeerId),
    /// Confirming or rejecting a key that is not held for the pair: the
    /// held keys changed since the admin looked.
    #[error("that key is not held for that server: the held keys changed, look again")]
    KeyNotHeld,
    /// Expecting the key the pair is pinned to already: it is no new key.
    #[error("that is the fingerprint of the key that server is paired with now, not of a new one")]
    KeyIsPinned,
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl From<sqlx::Error> for PeerError {
    fn from(e: sqlx::Error) -> Self {
        Self::Store(e.into())
    }
}

/// What redeeming a `federation` invite did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairRedeemed {
    /// The pair was made, and a use taken.
    Paired(Box<PeerRecord>),
    /// Nothing was made: the invite is not usable (or of another kind),
    /// as this says.
    Refused(InviteState),
    /// Nothing was made, and the invite keeps its use: the endpoint or
    /// the server id has a live pair.
    AlreadyPaired,
}

/// A pair row's columns, as [`record`] reads them: a macro, so each query
/// is one `concat!`ed literal.
macro_rules! columns {
    () => {
        "id, server_id, endpoint_id, display_name, alias, home_row, addrs, relays, paired_by, \
         invite_id, paired_at, revoked_at"
    };
}

fn hints(row: &sqlx::sqlite::SqliteRow, column: &str) -> Result<Vec<String>, sqlx::Error> {
    let text: String = row.try_get(column)?;
    serde_json::from_str(&text).map_err(|e| sqlx::Error::ColumnDecode {
        index: column.into(),
        source: e.into(),
    })
}

fn record(row: &sqlx::sqlite::SqliteRow) -> Result<PeerRecord, sqlx::Error> {
    Ok(PeerRecord {
        id: row.try_get("id")?,
        server_id: row.try_get("server_id")?,
        endpoint_id: row.try_get("endpoint_id")?,
        display_name: row.try_get("display_name")?,
        alias: row.try_get("alias")?,
        home_row: row.try_get("home_row")?,
        addrs: hints(row, "addrs")?,
        relays: hints(row, "relays")?,
        paired_by: row.try_get("paired_by")?,
        invite_id: row.try_get("invite_id")?,
        paired_at: row.try_get("paired_at")?,
        revoked_at: row.try_get("revoked_at")?,
    })
}

/// Keep `peer`, paired by `paired_by` with `invite_id`, on `conn`, unless
/// its endpoint or server id has a live pair: then `None`, and nothing is
/// written.
async fn insert_peer(
    conn: &mut sqlx::SqliteConnection,
    peer: NewPeer<'_>,
    paired_by: &str,
    invite_id: Option<&spoolframe_protocol_types::InviteId>,
    now: i64,
) -> Result<Option<PeerRecord>, sqlx::Error> {
    let taken: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM federation_peers \
                        WHERE revoked_at IS NULL AND (endpoint_id = ?1 OR server_id = ?2))",
    )
    .bind(peer.endpoint_id)
    .bind(peer.server_id)
    .fetch_one(&mut *conn)
    .await?;
    if taken {
        return Ok(None);
    }
    let id = Uuid::now_v7().hyphenated().to_string();
    let row = sqlx::query(concat!(
        "INSERT INTO federation_peers (id, server_id, endpoint_id, display_name, addrs, relays, \
                                       paired_by, invite_id, paired_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) RETURNING ",
        columns!()
    ))
    .bind(&id)
    .bind(peer.server_id)
    .bind(peer.endpoint_id)
    .bind(peer.display_name)
    .bind(serde_json::to_string(peer.addrs).expect("strings serialize"))
    .bind(serde_json::to_string(peer.relays).expect("strings serialize"))
    .bind(paired_by)
    .bind(invite_id)
    .bind(now)
    .fetch_one(&mut *conn)
    .await?;
    Ok(Some(record(&row)?))
}

/// Pair `id` expects no new key, on `conn`.
async fn clear_expected(conn: &mut sqlx::SqliteConnection, id: &PeerId) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE federation_peers \
         SET expected_fingerprint = NULL, expected_at = NULL, expected_by = NULL \
         WHERE id = ?1",
    )
    .bind(id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Whether pair `id` is live, on `conn`.
async fn peer_is_live(conn: &mut sqlx::SqliteConnection, id: &PeerId) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM federation_peers WHERE id = ?1 AND revoked_at IS NULL)",
    )
    .bind(id)
    .fetch_one(conn)
    .await
}

/// Pair `id`, live or not, on `conn`.
async fn fetch_peer(
    conn: &mut sqlx::SqliteConnection,
    id: &PeerId,
) -> Result<Option<PeerRecord>, sqlx::Error> {
    let row = sqlx::query(concat!(
        "SELECT ",
        columns!(),
        " FROM federation_peers WHERE id = ?1"
    ))
    .bind(id)
    .fetch_optional(conn)
    .await?;
    row.as_ref().map(record).transpose()
}

/// Whether `endpoint_id` (hex) has the fingerprint pair `id`'s admin said
/// to expect, in its time at `now`, on `conn` (M8-06).
async fn is_expected(
    conn: &mut sqlx::SqliteConnection,
    id: &PeerId,
    endpoint_id: &EndpointKey,
    now: i64,
) -> Result<bool, sqlx::Error> {
    let expected: Option<String> = sqlx::query_scalar(
        "SELECT expected_fingerprint FROM federation_peers \
         WHERE id = ?1 AND expected_at > ?2",
    )
    .bind(id)
    .bind(now - HELD_FOR)
    .fetch_optional(conn)
    .await?
    .flatten();
    Ok(expected.is_some_and(|expected| endpoint_id.fingerprint() == expected))
}

/// What saying hello again does for `endpoint_id`, a new key of pair
/// `id`, as read on `conn` at `now`, when that is all it does: nothing to
/// write. `None` when holding it writes: a key to add or a `last_seen`
/// to move, or keys out of their time to forget.
async fn hold_without_writing(
    conn: &mut sqlx::SqliteConnection,
    id: &PeerId,
    endpoint_id: &EndpointKey,
    now: i64,
) -> Result<Option<KeyHold>, sqlx::Error> {
    if !peer_is_live(&mut *conn, id).await? {
        return Ok(Some(KeyHold::NoPeer));
    }
    let expired: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM federation_peer_held_keys \
                        WHERE peer = ?1 \
                          AND (rejected_at <= ?2 OR (rejected_at IS NULL AND last_seen <= ?3)))",
    )
    .bind(id)
    .bind(now - REJECTED_FOR)
    .bind(now - HELD_FOR)
    .fetch_one(&mut *conn)
    .await?;
    if expired {
        return Ok(None);
    }
    let held: Option<(i64, Option<i64>)> = sqlx::query_as(
        "SELECT last_seen, rejected_at FROM federation_peer_held_keys \
         WHERE peer = ?1 AND endpoint_id = ?2",
    )
    .bind(id)
    .bind(endpoint_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(match held {
        Some((_, Some(_))) => Some(KeyHold::Rejected),
        Some((last_seen, None)) if now - last_seen < SEEN_EVERY => Some(KeyHold::Held),
        Some(_) => None,
        None => {
            let kept: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM federation_peer_held_keys \
                 WHERE peer = ?1 AND rejected_at IS NULL",
            )
            .bind(id)
            .fetch_one(&mut *conn)
            .await?;
            if kept >= MAX_HELD_KEYS && !is_expected(&mut *conn, id, endpoint_id, now).await? {
                Some(KeyHold::Full)
            } else {
                None
            }
        }
    })
}

impl Store {
    /// Every pair, live or not: the live first, then the unpaired, each
    /// newest first.
    pub async fn federation_peers(&self) -> Result<Vec<PeerRecord>, StoreError> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM federation_peers ORDER BY revoked_at IS NOT NULL, paired_at DESC, id DESC"
        ))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(record).collect::<Result<_, _>>()?)
    }

    /// Pair `id`, live or not.
    pub async fn federation_peer(&self, id: &PeerId) -> Result<Option<PeerRecord>, StoreError> {
        let mut conn = self.pool.acquire().await?;
        Ok(fetch_peer(&mut conn, id).await?)
    }

    /// The live pair whose key is `endpoint_id`.
    pub async fn live_peer_by_endpoint(
        &self,
        endpoint_id: &EndpointKey,
    ) -> Result<Option<PeerRecord>, StoreError> {
        self.one_peer(
            concat!(
                "SELECT ",
                columns!(),
                " FROM federation_peers WHERE endpoint_id = ?1 AND revoked_at IS NULL"
            ),
            &endpoint_id.to_string(),
        )
        .await
    }

    /// The live pair whose server id is `server_id`.
    pub async fn live_peer_by_server_id(
        &self,
        server_id: &ServerId,
    ) -> Result<Option<PeerRecord>, StoreError> {
        self.one_peer(
            concat!(
                "SELECT ",
                columns!(),
                " FROM federation_peers WHERE server_id = ?1 AND revoked_at IS NULL"
            ),
            server_id.as_str(),
        )
        .await
    }

    /// The live pair with `endpoint_id` and `server_id` that the invite
    /// whose code hashes to `capability_hash` made, if there is one: a
    /// redemption of the same invite again, by the server it paired,
    /// whose `Paired` reply was lost. It is answered from this row, and
    /// takes no use.
    pub async fn live_peer_by_invite(
        &self,
        capability_hash: &str,
        endpoint_id: &EndpointKey,
        server_id: &ServerId,
    ) -> Result<Option<PeerRecord>, StoreError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM federation_peers \
             WHERE endpoint_id = ?2 AND server_id = ?3 AND revoked_at IS NULL \
               AND invite_id = (SELECT id FROM invites WHERE capability_hash = ?1)"
        ))
        .bind(capability_hash)
        .bind(endpoint_id)
        .bind(server_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(record).transpose()?)
    }

    /// The row `query` finds by `value`, its one parameter.
    async fn one_peer(
        &self,
        query: &'static str,
        value: &str,
    ) -> Result<Option<PeerRecord>, StoreError> {
        let row = sqlx::query(query)
            .bind(value)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.as_ref().map(record).transpose()?)
    }

    /// Pair `peer` with the `federation` invite whose code hashes to
    /// `capability_hash`, and take one of its uses, in one transaction:
    /// the pair is paired by whoever made the invite. A peer whose
    /// endpoint or server id has a live pair already makes nothing, and
    /// the invite keeps its use.
    ///
    /// The use is taken first: a write, so the transaction holds the
    /// database's write lock from its first statement, and a redemption
    /// racing it waits, then sees what it left.
    pub async fn pair_by_invite(
        &self,
        capability_hash: &str,
        peer: NewPeer<'_>,
    ) -> Result<PairRedeemed, StoreError> {
        let now = self.now();
        let mut tx = self.begin_write().await?;
        let taken = match take_use(&mut tx, capability_hash, InviteKind::Federation, now).await? {
            Ok(taken) => taken,
            Err(refused) => {
                tx.rollback().await?;
                return Ok(PairRedeemed::Refused(refused));
            }
        };
        match insert_peer(
            &mut tx,
            peer,
            &taken.created_by,
            Some(&spoolframe_protocol::InviteId::from(taken.id)),
            now,
        )
        .await?
        {
            Some(record) => {
                tx.commit().await?;
                Ok(PairRedeemed::Paired(Box::new(record)))
            }
            None => {
                tx.rollback().await?;
                Ok(PairRedeemed::AlreadyPaired)
            }
        }
    }

    /// Keep `peer`, whose invite this server redeemed, paired by admin
    /// `paired_by`. [`PeerError::AlreadyPaired`] if its endpoint or
    /// server id has a live pair.
    pub async fn add_peer(
        &self,
        peer: NewPeer<'_>,
        paired_by: &str,
    ) -> Result<PeerRecord, PeerError> {
        let mut tx = self.begin_write().await?;
        let Some(record) = insert_peer(&mut tx, peer, paired_by, None, self.now()).await? else {
            tx.rollback().await?;
            return Err(PeerError::AlreadyPaired);
        };
        tx.commit().await?;
        Ok(record)
    }

    /// Unpair `id`: its row is revoked and kept. The row as it was, if it
    /// was live; `None` for one that was not, or no row.
    pub async fn revoke_peer(&self, id: &PeerId) -> Result<Option<PeerRecord>, StoreError> {
        self.revoke_peer_by(
            concat!(
                "UPDATE federation_peers SET revoked_at = ?2 \
                 WHERE id = ?1 AND revoked_at IS NULL RETURNING ",
                columns!()
            ),
            id,
            None,
        )
        .await
    }

    /// Unpair `pair`, as [`Self::revoke_peer`], only while it is live and
    /// its key is still `endpoint_id`: for a peer that said it unpaired
    /// on a connection that greeted `pair`. A pair made again since is
    /// another row, and is spared.
    pub async fn revoke_peer_if(
        &self,
        pair: &PeerId,
        endpoint_id: &EndpointKey,
    ) -> Result<Option<PeerRecord>, StoreError> {
        self.revoke_peer_by(
            concat!(
                "UPDATE federation_peers SET revoked_at = ?3 \
                 WHERE id = ?1 AND endpoint_id = ?2 AND revoked_at IS NULL RETURNING ",
                columns!()
            ),
            pair,
            Some(endpoint_id),
        )
        .await
    }

    /// Revoke the live row `query` finds by `values` (`?1`…), at now (the
    /// next parameter), with its grants and its users' tokens (P8-03), and
    /// forget the keys held for it and what it was last given of each
    /// library (P8-02).
    async fn revoke_peer_by(
        &self,
        query: &'static str,
        pair: &PeerId,
        endpoint_id: Option<&EndpointKey>,
    ) -> Result<Option<PeerRecord>, StoreError> {
        let now = self.now();
        let mut tx = self.begin_write().await?;
        let query = sqlx::query(query).bind(pair);
        let query = match endpoint_id {
            Some(endpoint_id) => query.bind(endpoint_id),
            None => query,
        };
        let row = query.bind(now).fetch_optional(&mut *tx).await?;
        let peer = row.as_ref().map(record).transpose()?;
        if let Some(peer) = &peer {
            sqlx::query("DELETE FROM federation_peer_held_keys WHERE peer = ?1")
                .bind(&peer.id)
                .execute(&mut *tx)
                .await?;
            clear_expected(&mut tx, &peer.id).await?;
            super::federation_grants::revoke_all(&mut tx, &peer.id, now).await?;
            // What it was last given (P8-02): nothing is shared any more.
            sqlx::query("DELETE FROM federation_sync_states WHERE peer = ?1")
                .bind(&peer.id)
                .execute(&mut *tx)
                .await?;
            // Its users' tokens (P8-03): nothing of this server's plays
            // for them any more.
            sqlx::query("DELETE FROM federation_tokens WHERE peer = ?1")
                .bind(&peer.id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(peer)
    }

    /// Hold `endpoint_id` (hex), which said it is live pair `id`'s server,
    /// for an admin. A key held already is only seen again, written at
    /// most once per [`SEEN_EVERY`]; a rejected one is refused; a new one
    /// past [`MAX_HELD_KEYS`] is dropped, unless it is the key the admin
    /// said to expect ([`Self::expect_peer_key`]). Keys out of their time are
    /// forgotten first. Nothing is written unless something changes, and
    /// the write lock is taken only then: a key that keeps saying hello
    /// is answered from a read.
    pub async fn hold_peer_key(
        &self,
        id: &PeerId,
        endpoint_id: &EndpointKey,
    ) -> Result<KeyHold, StoreError> {
        let now = self.now();
        {
            let mut conn = self.pool.acquire().await?;
            if let Some(hold) = hold_without_writing(&mut conn, id, endpoint_id, now).await? {
                return Ok(hold);
            }
        }
        // As read again under the lock: another hello may have written
        // since.
        let mut tx = self.begin_write().await?;
        if !peer_is_live(&mut tx, id).await? {
            tx.rollback().await?;
            return Ok(KeyHold::NoPeer);
        }
        sqlx::query(
            "DELETE FROM federation_peer_held_keys \
             WHERE peer = ?1 AND (rejected_at <= ?2 OR (rejected_at IS NULL AND last_seen <= ?3))",
        )
        .bind(id)
        .bind(now - REJECTED_FOR)
        .bind(now - HELD_FOR)
        .execute(&mut *tx)
        .await?;
        let held: Option<(i64, Option<i64>)> = sqlx::query_as(
            "SELECT last_seen, rejected_at FROM federation_peer_held_keys \
             WHERE peer = ?1 AND endpoint_id = ?2",
        )
        .bind(id)
        .bind(endpoint_id)
        .fetch_optional(&mut *tx)
        .await?;
        let hold = match held {
            Some((_, Some(_))) => KeyHold::Rejected,
            Some((last_seen, None)) => {
                if now - last_seen >= SEEN_EVERY {
                    sqlx::query(
                        "UPDATE federation_peer_held_keys SET last_seen = ?3 \
                         WHERE peer = ?1 AND endpoint_id = ?2",
                    )
                    .bind(id)
                    .bind(endpoint_id)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                }
                KeyHold::Held
            }
            None => {
                let kept: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM federation_peer_held_keys \
                     WHERE peer = ?1 AND rejected_at IS NULL",
                )
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
                // The key the admin said to expect is held past the others
                // (M8-06): they may be a stranger's, there to keep it out.
                if kept >= MAX_HELD_KEYS && !is_expected(&mut tx, id, endpoint_id, now).await? {
                    KeyHold::Full
                } else {
                    sqlx::query(
                        "INSERT INTO federation_peer_held_keys \
                             (peer, endpoint_id, first_seen, last_seen) \
                         VALUES (?1, ?2, ?3, ?3)",
                    )
                    .bind(id)
                    .bind(endpoint_id)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                    KeyHold::New
                }
            }
        };
        tx.commit().await?;
        Ok(hold)
    }

    /// The new keys kept for pair `id`, held and rejected, in their time:
    /// the first seen first.
    pub async fn held_peer_keys(&self, id: &PeerId) -> Result<Vec<HeldKey>, StoreError> {
        let now = self.now();
        let rows: Vec<(EndpointKey, i64, i64, Option<i64>)> = sqlx::query_as(
            "SELECT endpoint_id, first_seen, last_seen, rejected_at \
             FROM federation_peer_held_keys \
             WHERE peer = ?1 AND (rejected_at > ?2 OR (rejected_at IS NULL AND last_seen > ?3)) \
             ORDER BY first_seen, rowid",
        )
        .bind(id)
        .bind(now - REJECTED_FOR)
        .bind(now - HELD_FOR)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(endpoint_id, first_seen, last_seen, rejected_at)| HeldKey {
                    endpoint_id,
                    first_seen,
                    last_seen,
                    rejected_at,
                },
            )
            .collect())
    }

    /// Whether `endpoint_id` is held, not rejected and in its time, for
    /// live pair `id`, in `tx`: [`PeerError::NoSuchPeer`] or
    /// [`PeerError::KeyNotHeld`] if not.
    async fn check_held(
        &self,
        conn: &mut sqlx::SqliteConnection,
        id: &PeerId,
        endpoint_id: &EndpointKey,
    ) -> Result<(), PeerError> {
        if !peer_is_live(&mut *conn, id).await? {
            return Err(PeerError::NoSuchPeer(id.clone()));
        }
        let held: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM federation_peer_held_keys \
                            WHERE peer = ?1 AND endpoint_id = ?2 \
                              AND rejected_at IS NULL AND last_seen > ?3)",
        )
        .bind(id)
        .bind(endpoint_id)
        .bind(self.now() - HELD_FOR)
        .fetch_one(&mut *conn)
        .await?;
        if held {
            Ok(())
        } else {
            Err(PeerError::KeyNotHeld)
        }
    }

    /// Confirm `endpoint_id`, a key held for live pair `id`: the pin moves
    /// to it, the pair's held keys are forgotten, and the pair, its id and
    /// what hangs on it stay, but for the tokens minted for the old key.
    /// The row as it is now.
    /// [`PeerError::KeyNotHeld`] for a key that is not held for it (the
    /// admin confirms the key they saw, or nothing), and
    /// [`PeerError::AlreadyPaired`] for one that is another live pair's.
    pub async fn confirm_peer_key(
        &self,
        id: &PeerId,
        endpoint_id: &EndpointKey,
    ) -> Result<PeerRecord, PeerError> {
        let mut tx = self.begin_write().await?;
        self.check_held(&mut tx, id, endpoint_id).await?;
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM federation_peers \
                            WHERE revoked_at IS NULL AND endpoint_id = ?1)",
        )
        .bind(endpoint_id)
        .fetch_one(&mut *tx)
        .await?;
        if taken {
            return Err(PeerError::AlreadyPaired);
        }
        // The tokens minted for the old key go with its pin (F8-03): they
        // were its proxied plays', and it is no one's now.
        sqlx::query(
            "DELETE FROM federation_tokens WHERE peer = ?1 \
               AND device = (SELECT endpoint_id FROM federation_peers WHERE id = ?1)",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query(concat!(
            "UPDATE federation_peers SET endpoint_id = ?2 WHERE id = ?1 RETURNING ",
            columns!()
        ))
        .bind(id)
        .bind(endpoint_id)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM federation_peer_held_keys WHERE peer = ?1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        // What was expected is the pair's key now, or was not the key the
        // admin chose: either way, nothing is expected any more.
        clear_expected(&mut tx, id).await?;
        tx.commit().await?;
        Ok(record(&row)?)
    }

    /// Reject `endpoint_id`, a key held for live pair `id`: it reaches
    /// nothing, and is refused, not held again, for [`REJECTED_FOR`]. The
    /// pair's row. [`PeerError::KeyNotHeld`] as for
    /// [`Self::confirm_peer_key`].
    pub async fn reject_peer_key(
        &self,
        id: &PeerId,
        endpoint_id: &EndpointKey,
    ) -> Result<PeerRecord, PeerError> {
        let mut tx = self.begin_write().await?;
        self.check_held(&mut tx, id, endpoint_id).await?;
        sqlx::query(
            "UPDATE federation_peer_held_keys SET rejected_at = ?3 \
             WHERE peer = ?1 AND endpoint_id = ?2",
        )
        .bind(id)
        .bind(endpoint_id)
        .bind(self.now())
        .execute(&mut *tx)
        .await?;
        // The admin rejected the key they had said to expect: it is not
        // to be held past the others any more.
        if is_expected(&mut tx, id, endpoint_id, self.now()).await? {
            clear_expected(&mut tx, id).await?;
        }
        let peer = fetch_peer(&mut tx, id)
            .await?
            .ok_or_else(|| PeerError::NoSuchPeer(id.clone()))?;
        tx.commit().await?;
        Ok(peer)
    }

    /// Expect `fingerprint` (as [`spoolframe_protocol::fingerprint::parse`]
    /// writes it) as live pair `id`'s new key, entered by admin `by`, or
    /// expect none (M8-06). A key with it is held past [`MAX_HELD_KEYS`]
    /// for [`HELD_FOR`] from now; it is still the admin who confirms it.
    /// The pair's row. [`PeerError::NoSuchPeer`] for a pair that is not
    /// live, [`PeerError::KeyIsPinned`] for the fingerprint of its key
    /// now.
    pub async fn expect_peer_key(
        &self,
        id: &PeerId,
        fingerprint: Option<&str>,
        by: &str,
    ) -> Result<PeerRecord, PeerError> {
        let mut tx = self.begin_write().await?;
        let peer = fetch_peer(&mut tx, id)
            .await?
            .filter(PeerRecord::live)
            .ok_or_else(|| PeerError::NoSuchPeer(id.clone()))?;
        match fingerprint {
            Some(fingerprint) => {
                if peer.endpoint_id.fingerprint() == fingerprint {
                    return Err(PeerError::KeyIsPinned);
                }
                sqlx::query(
                    "UPDATE federation_peers \
                     SET expected_fingerprint = ?2, expected_at = ?3, expected_by = ?4 \
                     WHERE id = ?1",
                )
                .bind(id)
                .bind(fingerprint)
                .bind(self.now())
                .bind(by)
                .execute(&mut *tx)
                .await?;
            }
            None => clear_expected(&mut tx, id).await?,
        }
        tx.commit().await?;
        Ok(peer)
    }

    /// Call live pair `id` `alias` here, or by what it called itself
    /// (`None`). The pair's row. [`PeerError::NoSuchPeer`] for a pair that
    /// is not live.
    pub async fn set_peer_alias(
        &self,
        id: &PeerId,
        alias: Option<&str>,
    ) -> Result<PeerRecord, PeerError> {
        let mut tx = self.begin_write().await?;
        if !peer_is_live(&mut tx, id).await? {
            return Err(PeerError::NoSuchPeer(id.clone()));
        }
        sqlx::query("UPDATE federation_peers SET alias = ?2 WHERE id = ?1")
            .bind(id)
            .bind(alias)
            .execute(&mut *tx)
            .await?;
        let peer = fetch_peer(&mut tx, id).await?;
        tx.commit().await?;
        peer.ok_or_else(|| PeerError::NoSuchPeer(id.clone()))
    }

    /// Live pair `id` now calls itself `name`. Whether that changed what it
    /// was called here: a pair that kept its name, or is not live, is left
    /// as it was. An alias still wins over it in [`PeerRecord::name`].
    pub async fn set_peer_display_name(&self, id: &PeerId, name: &str) -> Result<bool, StoreError> {
        let done = sqlx::query(
            "UPDATE federation_peers SET display_name = ?2 \
             WHERE id = ?1 AND revoked_at IS NULL AND display_name <> ?2",
        )
        .bind(id)
        .bind(name)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Show live pair `id`'s own Home row to this server's users, or not.
    /// The pair's row. [`PeerError::NoSuchPeer`] for a pair that is not
    /// live.
    pub async fn set_peer_home_row(
        &self,
        id: &PeerId,
        shown: bool,
    ) -> Result<PeerRecord, PeerError> {
        let mut tx = self.begin_write().await?;
        if !peer_is_live(&mut tx, id).await? {
            return Err(PeerError::NoSuchPeer(id.clone()));
        }
        sqlx::query("UPDATE federation_peers SET home_row = ?2 WHERE id = ?1")
            .bind(id)
            .bind(shown)
            .execute(&mut *tx)
            .await?;
        let peer = fetch_peer(&mut tx, id).await?;
        tx.commit().await?;
        peer.ok_or_else(|| PeerError::NoSuchPeer(id.clone()))
    }

    /// The new key live pair `id`'s admin said to expect, in its time.
    pub async fn expected_peer_key(&self, id: &PeerId) -> Result<Option<ExpectedKey>, StoreError> {
        let row: Option<(Option<String>, Option<i64>, Option<String>)> = sqlx::query_as(
            "SELECT expected_fingerprint, expected_at, expected_by FROM federation_peers \
             WHERE id = ?1 AND revoked_at IS NULL AND expected_at > ?2",
        )
        .bind(id)
        .bind(self.now() - HELD_FOR)
        .fetch_optional(&self.pool)
        .await?;
        Ok(match row {
            Some((Some(fingerprint), Some(expected_at), Some(expected_by))) => Some(ExpectedKey {
                fingerprint,
                expected_at,
                expected_by,
            }),
            _ => None,
        })
    }

    /// Pair `id` is connected now: its last seen moves to now, written
    /// at most once a minute.
    pub async fn peer_seen(&self, id: &PeerId) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE federation_peers SET last_seen = ?2 \
             WHERE id = ?1 AND (last_seen IS NULL OR last_seen <= ?2 - 60)",
        )
        .bind(id)
        .bind(self.now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Pair `id` is reached at `addrs` from now: for a test whose pair's
    /// new key answers elsewhere.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn set_peer_addrs(&self, id: &PeerId, addrs: &[String]) -> Result<(), StoreError> {
        sqlx::query("UPDATE federation_peers SET addrs = ?2 WHERE id = ?1")
            .bind(id)
            .bind(serde_json::to_string(addrs).expect("strings serialize"))
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// The live pair whose key is `endpoint_id` said hello under another
    /// server id now, and was refused.
    pub async fn peer_identity_refused(&self, endpoint_id: &EndpointKey) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE federation_peers SET identity_refused_at = ?2 \
             WHERE endpoint_id = ?1 AND revoked_at IS NULL",
        )
        .bind(endpoint_id)
        .bind(self.now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Pair `id`'s last seen connected and its last hello under another
    /// server id, Unix seconds: `None` for one never so.
    pub async fn peer_presence(
        &self,
        id: &PeerId,
    ) -> Result<(Option<i64>, Option<i64>), StoreError> {
        let row: Option<(Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT last_seen, identity_refused_at FROM federation_peers WHERE id = ?1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::super::invites::{InviteKind, InviteOrigin, NewInvite};
    use super::super::test_helpers::{TestStore, test_store};
    use super::*;
    use spoolframe_types::Role;

    const SB_KEY: EndpointKey = EndpointKey::from_bytes([0x0b; 32]);
    const SB_NEW_KEY: EndpointKey = EndpointKey::from_bytes([0x0c; 32]);
    const SB_ID: &str = "mzxw6ytbojtg633c";
    static SB: std::sync::LazyLock<ServerId> = std::sync::LazyLock::new(|| sid(SB_ID));

    fn sid(id: &str) -> ServerId {
        id.parse().unwrap()
    }

    fn addrs() -> Vec<String> {
        vec!["203.0.113.7:7420".to_owned()]
    }

    fn sb<'a>(addrs: &'a [String]) -> NewPeer<'a> {
        NewPeer {
            server_id: &SB,
            endpoint_id: &SB_KEY,
            display_name: "Bob's server",
            addrs,
            relays: &[],
        }
    }

    async fn with_invite(test: &str, kind: InviteKind, uses: u32) -> TestStore {
        let store = test_store(test).await;
        store
            .create_invite(NewInvite {
                kind,
                capability_hash: "h1",
                role: Role::Consumer,
                note: None,
                uses,
                expires_at: store.now() + 3600,
                created_by: "alice",
                origin: &InviteOrigin::Web,
            })
            .await
            .unwrap();
        store
    }

    #[tokio::test]
    async fn redeeming_a_federation_invite_pairs_and_takes_a_use() {
        let store = with_invite("fed-pair", InviteKind::Federation, 2).await;
        let addrs = addrs();
        let PairRedeemed::Paired(peer) = store.pair_by_invite("h1", sb(&addrs)).await.unwrap()
        else {
            panic!("not paired");
        };
        assert_eq!(
            (
                peer.server_id.as_str(),
                peer.endpoint_id,
                peer.paired_by.as_str()
            ),
            (SB_ID, SB_KEY, "alice")
        );
        assert_eq!(peer.addrs, addrs);
        assert!(peer.live());
        let invite = &store.live_invites().await.unwrap()[0];
        assert_eq!(
            peer.invite_id
                .as_ref()
                .map(spoolframe_protocol_types::InviteId::as_str),
            Some(invite.id.as_str())
        );
        assert_eq!(invite.uses_left, 1);
        assert_eq!(
            store.live_peer_by_endpoint(&SB_KEY).await.unwrap(),
            Some((*peer).clone())
        );
        assert_eq!(
            store.live_peer_by_server_id(&SB).await.unwrap(),
            Some(*peer)
        );
    }

    /// A pair's id is stored as the text it always was (a v7 UUID), and is
    /// read back as a `PeerId` of that text, by the list and by the id.
    #[tokio::test]
    async fn a_pair_s_id_is_stored_as_its_text_and_read_back_typed() {
        let store = with_invite("fed-peer-id", InviteKind::Federation, 1).await;
        let PairRedeemed::Paired(peer) = store.pair_by_invite("h1", sb(&[])).await.unwrap() else {
            panic!("not paired");
        };
        let stored: String = sqlx::query_scalar("SELECT id FROM federation_peers")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(peer.id.as_str(), stored);
        assert!(uuid::Uuid::try_parse(&stored).is_ok());
        let again = PeerId::from(stored);
        assert_eq!(store.federation_peer(&again).await.unwrap(), Some(*peer));
    }

    /// A server paired already makes nothing, by key or by server id, and
    /// the invite keeps its use.
    #[tokio::test]
    async fn a_paired_server_cannot_pair_again_and_the_use_is_kept() {
        let store = with_invite("fed-pair-again", InviteKind::Federation, 3).await;
        store.pair_by_invite("h1", sb(&[])).await.unwrap();
        let same_key = NewPeer {
            server_id: &sid("aaaaaaaaaaaaaaaa"),
            ..sb(&[])
        };
        let same_id = NewPeer {
            endpoint_id: &SB_NEW_KEY,
            ..sb(&[])
        };
        for peer in [same_key, same_id] {
            assert_eq!(
                store.pair_by_invite("h1", peer).await.unwrap(),
                PairRedeemed::AlreadyPaired
            );
        }
        assert_eq!(store.live_invites().await.unwrap()[0].uses_left, 2);
        assert_eq!(store.federation_peers().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn another_kind_s_code_pairs_nothing_and_keeps_its_use() {
        let store = with_invite("fed-wrong-kind", InviteKind::CreateUser, 1).await;
        assert_eq!(
            store.pair_by_invite("h1", sb(&[])).await.unwrap(),
            PairRedeemed::Refused(InviteState::Usable {
                kind: InviteKind::CreateUser,
                role: Role::Consumer,
            })
        );
        assert_eq!(
            store.pair_by_invite("no-such", sb(&[])).await.unwrap(),
            PairRedeemed::Refused(InviteState::Invalid)
        );
        assert_eq!(store.live_invites().await.unwrap()[0].uses_left, 1);
        assert!(store.federation_peers().await.unwrap().is_empty());
    }

    /// Unpairing keeps the row, revoked; pairing again makes a new one.
    /// A pair seen connected is kept as seen at most once a minute; a
    /// hello under another server id is kept for its live row alone.
    #[tokio::test]
    async fn a_pair_s_last_seen_and_a_changed_id_are_kept() {
        let store = test_store("fed-presence").await;
        let peer = store.add_peer(sb(&addrs()), "alice").await.unwrap();
        assert_eq!(store.peer_presence(&peer.id).await.unwrap(), (None, None));
        let first = store.now();
        store.peer_seen(&peer.id).await.unwrap();
        store.clock().advance(std::time::Duration::from_secs(30));
        store.peer_seen(&peer.id).await.unwrap();
        assert_eq!(store.peer_presence(&peer.id).await.unwrap().0, Some(first));
        store.clock().advance(std::time::Duration::from_secs(30));
        store.peer_seen(&peer.id).await.unwrap();
        assert_eq!(
            store.peer_presence(&peer.id).await.unwrap().0,
            Some(first + 60)
        );
        store.peer_identity_refused(&SB_NEW_KEY).await.unwrap();
        assert_eq!(store.peer_presence(&peer.id).await.unwrap().1, None);
        store.peer_identity_refused(&SB_KEY).await.unwrap();
        assert_eq!(
            store.peer_presence(&peer.id).await.unwrap().1,
            Some(first + 60)
        );
    }

    #[tokio::test]
    async fn an_unpaired_row_is_kept_and_a_new_pair_is_a_new_row() {
        let store = with_invite("fed-unpair", InviteKind::Federation, 2).await;
        let PairRedeemed::Paired(first) = store.pair_by_invite("h1", sb(&[])).await.unwrap() else {
            panic!("not paired");
        };
        store.clock().advance(std::time::Duration::from_secs(5));
        let revoked = store.revoke_peer(&first.id).await.unwrap().unwrap();
        assert_eq!(revoked.revoked_at, Some(store.now()));
        assert_eq!(store.revoke_peer(&first.id).await.unwrap(), None);
        assert_eq!(store.live_peer_by_endpoint(&SB_KEY).await.unwrap(), None);
        let PairRedeemed::Paired(second) = store.pair_by_invite("h1", sb(&[])).await.unwrap()
        else {
            panic!("not paired again");
        };
        assert_ne!(second.id, first.id);
        let all = store.federation_peers().await.unwrap();
        assert_eq!(
            all.iter()
                .map(|p| (p.id.as_str(), p.live()))
                .collect::<Vec<_>>(),
            [(second.id.as_str(), true), (first.id.as_str(), false)]
        );
    }

    /// The side that redeemed another's invite keeps its row with no
    /// invite of its own.
    #[tokio::test]
    async fn the_redeeming_side_keeps_its_row_paired_by_its_admin() {
        let store = test_store("fed-add").await;
        let peer = store.add_peer(sb(&addrs()), "bob").await.unwrap();
        assert_eq!(peer.paired_by, "bob");
        assert_eq!(peer.invite_id, None);
        assert!(matches!(
            store.add_peer(sb(&[]), "bob").await,
            Err(PeerError::AlreadyPaired)
        ));
        assert_eq!(
            store
                .revoke_peer_if(&peer.id, &SB_KEY)
                .await
                .unwrap()
                .map(|p| p.id),
            Some(peer.id)
        );
        assert!(
            store
                .live_peer_by_endpoint(&SB_KEY)
                .await
                .unwrap()
                .is_none()
        );
    }

    /// The invite that made a pair finds it again for the same endpoint and
    /// server id, and only for them; another invite finds nothing, and so
    /// does the pair once revoked. Looking takes no use.
    #[tokio::test]
    async fn redeem_replay_takes_no_use() {
        let store = with_invite("fed-replay", InviteKind::Federation, 2).await;
        let PairRedeemed::Paired(first) = store.pair_by_invite("h1", sb(&[])).await.unwrap() else {
            panic!("not paired");
        };
        let found = |hash: &'static str, key: EndpointKey, id: &'static str| {
            let store = &store;
            async move {
                store
                    .live_peer_by_invite(hash, &key, &sid(id))
                    .await
                    .unwrap()
                    .map(|p| p.id)
            }
        };
        assert_eq!(found("h1", SB_KEY, SB_ID).await, Some(first.id.clone()));
        assert_eq!(found("h1", SB_NEW_KEY, SB_ID).await, None);
        assert_eq!(found("h1", SB_KEY, "aaaaaaaaaaaaaaaa").await, None);
        assert_eq!(found("h2", SB_KEY, SB_ID).await, None);
        assert!(matches!(
            store.invite_state("h1").await.unwrap(),
            InviteState::Usable { .. }
        ));
        store.revoke_peer(&first.id).await.unwrap().unwrap();
        assert_eq!(found("h1", SB_KEY, SB_ID).await, None);
    }

    /// An unpairing of the pair a connection greeted spares the pair made
    /// again since, and one under another key.
    #[tokio::test]
    async fn revoke_peer_if_spares_a_newer_pair() {
        let store = test_store("fed-revoke-if").await;
        let first = store.add_peer(sb(&[]), "bob").await.unwrap();
        store.revoke_peer(&first.id).await.unwrap().unwrap();
        let second = store.add_peer(sb(&[]), "bob").await.unwrap();
        assert_eq!(
            store.revoke_peer_if(&first.id, &SB_KEY).await.unwrap(),
            None
        );
        assert_eq!(
            store.revoke_peer_if(&second.id, &SB_NEW_KEY).await.unwrap(),
            None
        );
        assert_eq!(
            store
                .live_peer_by_endpoint(&SB_KEY)
                .await
                .unwrap()
                .map(|p| p.id),
            Some(second.id)
        );
    }

    /// A key of its own for each `n`.
    fn key(n: u8) -> EndpointKey {
        EndpointKey::from_bytes([n; 32])
    }

    fn held(keys: &[HeldKey]) -> Vec<EndpointKey> {
        keys.iter().map(|k| k.endpoint_id).collect()
    }

    /// P8-01's key rotation: the admin confirms the key they saw, which
    /// moves the pin and forgets the pair's other held keys. A key that
    /// said hello after it is never the one pinned.
    #[tokio::test]
    async fn the_key_confirmed_is_the_one_named_never_a_later_one() {
        let store = test_store("fed-key").await;
        let peer = store.add_peer(sb(&[]), "bob").await.unwrap();
        let (a, b) = (key(0xa1), key(0xb2));
        assert_eq!(
            store.hold_peer_key(&peer.id, &a).await.unwrap(),
            KeyHold::New
        );
        store.clock().advance(std::time::Duration::from_secs(5));
        assert_eq!(
            store.hold_peer_key(&peer.id, &b).await.unwrap(),
            KeyHold::New
        );
        assert_eq!(held(&store.held_peer_keys(&peer.id).await.unwrap()), [a, b]);
        let confirmed = store.confirm_peer_key(&peer.id, &a).await.unwrap();
        assert_eq!(
            (confirmed.id.as_str(), confirmed.endpoint_id),
            (peer.id.as_str(), a)
        );
        assert!(store.held_peer_keys(&peer.id).await.unwrap().is_empty());
        assert_eq!(store.live_peer_by_endpoint(&SB_KEY).await.unwrap(), None);
        assert_eq!(store.live_peer_by_endpoint(&b).await.unwrap(), None);
        assert_eq!(
            store.live_peer_by_endpoint(&a).await.unwrap().map(|p| p.id),
            Some(peer.id)
        );
    }

    /// Confirming or rejecting a key that is not held changes nothing:
    /// the pin and the held keys stay as they were.
    #[tokio::test]
    async fn a_key_that_is_not_held_is_neither_confirmed_nor_rejected() {
        let store = test_store("fed-key-not-held").await;
        let peer = store.add_peer(sb(&[]), "bob").await.unwrap();
        let (a, b) = (key(0xa1), key(0xb2));
        store.hold_peer_key(&peer.id, &a).await.unwrap();
        let before = store.held_peer_keys(&peer.id).await.unwrap();
        assert!(matches!(
            store.confirm_peer_key(&peer.id, &b).await,
            Err(PeerError::KeyNotHeld)
        ));
        assert!(matches!(
            store.reject_peer_key(&peer.id, &b).await,
            Err(PeerError::KeyNotHeld)
        ));
        assert_eq!(store.held_peer_keys(&peer.id).await.unwrap(), before);
        assert_eq!(
            store.federation_peer(&peer.id).await.unwrap().unwrap(),
            peer
        );
    }

    /// A rejected key is refused, not held again, for a day; then it is
    /// forgotten.
    #[tokio::test]
    async fn a_rejected_key_is_refused_for_a_day() {
        let store = test_store("fed-key-rejected").await;
        let peer = store.add_peer(sb(&[]), "bob").await.unwrap();
        let a = key(0xa1);
        store.hold_peer_key(&peer.id, &a).await.unwrap();
        let row = store.reject_peer_key(&peer.id, &a).await.unwrap();
        assert_eq!(row.endpoint_id, SB_KEY);
        assert_eq!(
            store.hold_peer_key(&peer.id, &a).await.unwrap(),
            KeyHold::Rejected
        );
        let kept = store.held_peer_keys(&peer.id).await.unwrap();
        assert_eq!(kept[0].rejected_at, Some(store.now()));
        assert!(matches!(
            store.confirm_peer_key(&peer.id, &a).await,
            Err(PeerError::KeyNotHeld)
        ));
        store
            .clock()
            .advance(std::time::Duration::from_secs(REJECTED_FOR as u64));
        assert!(store.held_peer_keys(&peer.id).await.unwrap().is_empty());
        assert_eq!(
            store.hold_peer_key(&peer.id, &a).await.unwrap(),
            KeyHold::New
        );
    }

    /// With [`MAX_HELD_KEYS`] held, a new key is dropped, and the keys the
    /// admin sees stay; a rejected one frees its place at once.
    #[tokio::test]
    async fn with_the_held_keys_full_a_new_key_is_not_held() {
        let store = test_store("fed-key-full").await;
        let peer = store.add_peer(sb(&[]), "bob").await.unwrap();
        let keys: Vec<EndpointKey> = (1..=MAX_HELD_KEYS as u8).map(key).collect();
        for k in &keys {
            assert_eq!(
                store.hold_peer_key(&peer.id, k).await.unwrap(),
                KeyHold::New
            );
        }
        let late = key(0xee);
        assert_eq!(
            store.hold_peer_key(&peer.id, &late).await.unwrap(),
            KeyHold::Full
        );
        assert_eq!(held(&store.held_peer_keys(&peer.id).await.unwrap()), keys);
        // A key held already is still seen.
        assert_eq!(
            store.hold_peer_key(&peer.id, &keys[1]).await.unwrap(),
            KeyHold::Held
        );
    }

    /// M8-06: four keys a stranger had held for a pair, rejected, keep the
    /// pair's own new key out no longer; they stay refused for their day.
    #[tokio::test]
    async fn a_rejected_key_frees_its_place_at_once() {
        let store = test_store("fed-key-reject-frees").await;
        let peer = store.add_peer(sb(&[]), "bob").await.unwrap();
        let strangers: Vec<EndpointKey> = (1..=MAX_HELD_KEYS as u8).map(key).collect();
        for k in &strangers {
            store.hold_peer_key(&peer.id, k).await.unwrap();
        }
        for k in &strangers {
            store.reject_peer_key(&peer.id, k).await.unwrap();
        }
        let own = key(0xee);
        assert_eq!(
            store.hold_peer_key(&peer.id, &own).await.unwrap(),
            KeyHold::New
        );
        assert_eq!(
            store.hold_peer_key(&peer.id, &strangers[0]).await.unwrap(),
            KeyHold::Rejected
        );
        store.confirm_peer_key(&peer.id, &own).await.unwrap();
    }

    /// The fingerprint of the key `n` makes, as an admin would type it.
    fn print(n: u8) -> String {
        key(n).fingerprint()
    }

    /// M8-06: four keys a stranger had held for a pair keep out the one
    /// key its admin said to expect no longer; a fifth that is not it is
    /// still dropped, and the expected key is confirmed as any other.
    #[tokio::test]
    async fn the_expected_key_is_held_past_the_strangers_keys() {
        let store = test_store("fed-key-expected").await;
        let peer = store.add_peer(sb(&[]), "bob").await.unwrap();
        for k in (1..=MAX_HELD_KEYS as u8).map(key) {
            store.hold_peer_key(&peer.id, &k).await.unwrap();
        }
        store
            .expect_peer_key(&peer.id, Some(&print(0xee)), "bob")
            .await
            .unwrap();
        assert_eq!(
            store.hold_peer_key(&peer.id, &key(0xdd)).await.unwrap(),
            KeyHold::Full
        );
        assert_eq!(
            store.hold_peer_key(&peer.id, &key(0xee)).await.unwrap(),
            KeyHold::New
        );
        assert_eq!(
            store.hold_peer_key(&peer.id, &key(0xee)).await.unwrap(),
            KeyHold::Held
        );
        assert_eq!(
            store.hold_peer_key(&peer.id, &key(0xdd)).await.unwrap(),
            KeyHold::Full
        );
        let moved = store.confirm_peer_key(&peer.id, &key(0xee)).await.unwrap();
        assert_eq!(moved.endpoint_id, key(0xee));
    }

    /// What the admin entered is kept, by whom, and shown until it is
    /// cleared, used or out of its week.
    #[tokio::test]
    async fn the_expected_key_is_kept_until_cleared_used_or_a_week_old() {
        let store = test_store("fed-key-expected-kept").await;
        let peer = store.add_peer(sb(&[]), "bob").await.unwrap();
        assert_eq!(store.expected_peer_key(&peer.id).await.unwrap(), None);
        store
            .expect_peer_key(&peer.id, Some(&print(0xee)), "bob")
            .await
            .unwrap();
        assert_eq!(
            store.expected_peer_key(&peer.id).await.unwrap(),
            Some(ExpectedKey {
                fingerprint: print(0xee),
                expected_at: store.now(),
                expected_by: "bob".into(),
            })
        );
        store.expect_peer_key(&peer.id, None, "bob").await.unwrap();
        assert_eq!(store.expected_peer_key(&peer.id).await.unwrap(), None);

        // Confirmed, the key it named is the pair's, and nothing is
        // expected any more.
        store
            .expect_peer_key(&peer.id, Some(&print(0xee)), "bob")
            .await
            .unwrap();
        store.hold_peer_key(&peer.id, &key(0xee)).await.unwrap();
        store.confirm_peer_key(&peer.id, &key(0xee)).await.unwrap();
        assert_eq!(store.expected_peer_key(&peer.id).await.unwrap(), None);

        // Its key rejected, the admin changed their mind about it.
        store
            .expect_peer_key(&peer.id, Some(&print(0xa1)), "bob")
            .await
            .unwrap();
        store.hold_peer_key(&peer.id, &key(0xa1)).await.unwrap();
        store.reject_peer_key(&peer.id, &key(0xa1)).await.unwrap();
        assert_eq!(store.expected_peer_key(&peer.id).await.unwrap(), None);

        // Another key rejected leaves it.
        store
            .expect_peer_key(&peer.id, Some(&print(0xa2)), "bob")
            .await
            .unwrap();
        store.hold_peer_key(&peer.id, &key(0xa3)).await.unwrap();
        store.reject_peer_key(&peer.id, &key(0xa3)).await.unwrap();
        assert!(store.expected_peer_key(&peer.id).await.unwrap().is_some());

        store
            .clock()
            .advance(std::time::Duration::from_secs(HELD_FOR as u64));
        assert_eq!(store.expected_peer_key(&peer.id).await.unwrap(), None);
    }

    /// Out of its week, the expected key is held only as any other: past
    /// the strangers' keys, dropped.
    #[tokio::test]
    async fn an_expected_key_a_week_old_is_not_held_past_the_others() {
        let store = test_store("fed-key-expected-old").await;
        let peer = store.add_peer(sb(&[]), "bob").await.unwrap();
        store
            .expect_peer_key(&peer.id, Some(&print(0xee)), "bob")
            .await
            .unwrap();
        store
            .clock()
            .advance(std::time::Duration::from_secs(HELD_FOR as u64));
        for k in (1..=MAX_HELD_KEYS as u8).map(key) {
            store.hold_peer_key(&peer.id, &k).await.unwrap();
        }
        assert_eq!(
            store.hold_peer_key(&peer.id, &key(0xee)).await.unwrap(),
            KeyHold::Full
        );
    }

    /// The key the pair is pinned to is not a new key to expect, and an
    /// unpaired server expects nothing.
    #[tokio::test]
    async fn the_pinned_key_and_an_unpaired_server_expect_nothing() {
        let store = test_store("fed-key-expected-refused").await;
        let peer = store.add_peer(sb(&[]), "bob").await.unwrap();
        let pinned = SB_KEY.fingerprint();
        assert!(matches!(
            store.expect_peer_key(&peer.id, Some(&pinned), "bob").await,
            Err(PeerError::KeyIsPinned)
        ));
        assert_eq!(store.expected_peer_key(&peer.id).await.unwrap(), None);
        store
            .expect_peer_key(&peer.id, Some(&print(0xee)), "bob")
            .await
            .unwrap();
        store.revoke_peer(&peer.id).await.unwrap();
        assert_eq!(store.expected_peer_key(&peer.id).await.unwrap(), None);
        assert!(matches!(
            store
                .expect_peer_key(&peer.id, Some(&print(0xee)), "bob")
                .await,
            Err(PeerError::NoSuchPeer(_))
        ));
    }

    /// An alias is shown in place of what the pair called itself, which
    /// is kept, and cleared shows that again.
    #[tokio::test]
    async fn an_alias_is_the_pair_s_name_until_cleared() {
        let store = test_store("fed-peer-alias").await;
        let peer = store.add_peer(sb(&[]), "bob").await.unwrap();
        assert_eq!((peer.alias.as_deref(), peer.name()), (None, "Bob's server"));
        let named = store.set_peer_alias(&peer.id, Some("Mum's")).await.unwrap();
        assert_eq!(
            (named.name(), named.display_name.as_str()),
            ("Mum's", "Bob's server")
        );
        assert_eq!(store.federation_peer(&peer.id).await.unwrap(), Some(named));
        let cleared = store.set_peer_alias(&peer.id, None).await.unwrap();
        assert_eq!(
            (cleared.alias, cleared.display_name),
            (None, "Bob's server".to_owned())
        );
    }

    /// A pair that renamed itself is called the new name, unless it has an
    /// alias here; the same name, or a revoked pair, changes nothing.
    #[tokio::test]
    async fn a_pair_that_renamed_itself_is_called_the_new_name() {
        let store = test_store("fed-peer-display-name").await;
        let peer = store.add_peer(sb(&[]), "bob").await.unwrap();
        assert!(
            !store
                .set_peer_display_name(&peer.id, "Bob's server")
                .await
                .unwrap()
        );
        assert!(
            store
                .set_peer_display_name(&peer.id, "Bob's den")
                .await
                .unwrap()
        );
        let renamed = store.federation_peer(&peer.id).await.unwrap().unwrap();
        assert_eq!(renamed.name(), "Bob's den");
        let named = store.set_peer_alias(&peer.id, Some("Mum's")).await.unwrap();
        assert_eq!(
            (named.name(), named.display_name.as_str()),
            ("Mum's", "Bob's den")
        );
        store.revoke_peer(&peer.id).await.unwrap();
        assert!(
            !store
                .set_peer_display_name(&peer.id, "Bob's attic")
                .await
                .unwrap()
        );
    }

    /// A pair's Home row is on until turned off, and that pair's alone.
    #[tokio::test]
    async fn a_pair_s_home_row_is_turned_off_and_on_alone() {
        let store = test_store("fed-peer-home-row").await;
        let peer = store.add_peer(sb(&[]), "bob").await.unwrap();
        let other = store
            .add_peer(
                NewPeer {
                    server_id: &sid("nfxgq4lpmvzhizlo"),
                    endpoint_id: &SB_NEW_KEY,
                    display_name: "Carol's server",
                    addrs: &[],
                    relays: &[],
                },
                "bob",
            )
            .await
            .unwrap();
        assert!(peer.home_row);
        assert!(
            !store
                .set_peer_home_row(&peer.id, false)
                .await
                .unwrap()
                .home_row
        );
        let rows = |peers: Vec<PeerRecord>| {
            peers
                .into_iter()
                .map(|p| (p.id, p.home_row))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            rows(store.federation_peers().await.unwrap()),
            [(other.id.clone(), true), (peer.id.clone(), false)]
        );
        assert!(
            store
                .set_peer_home_row(&peer.id, true)
                .await
                .unwrap()
                .home_row
        );
    }

    /// An unpaired server is neither renamed nor has its row turned off.
    #[tokio::test]
    async fn an_unpaired_server_is_neither_renamed_nor_its_row_turned_off() {
        let store = test_store("fed-peer-alias-revoked").await;
        let peer = store.add_peer(sb(&[]), "bob").await.unwrap();
        store.revoke_peer(&peer.id).await.unwrap();
        assert!(matches!(
            store.set_peer_alias(&peer.id, Some("Mum's")).await,
            Err(PeerError::NoSuchPeer(_))
        ));
        assert!(matches!(
            store.set_peer_home_row(&peer.id, false).await,
            Err(PeerError::NoSuchPeer(_))
        ));
        let kept = store.federation_peer(&peer.id).await.unwrap().unwrap();
        assert_eq!((kept.alias, kept.home_row), (None, true));
    }

    /// A key held already is seen again without a write, but once per
    /// [`SEEN_EVERY`]; one not seen for [`HELD_FOR`] is forgotten.
    #[tokio::test]
    async fn a_held_key_is_seen_at_most_hourly_and_forgotten_after_a_week() {
        let store = test_store("fed-key-seen").await;
        let peer = store.add_peer(sb(&[]), "bob").await.unwrap();
        let a = key(0xa1);
        store.hold_peer_key(&peer.id, &a).await.unwrap();
        let first = store.now();
        store.clock().advance(std::time::Duration::from_secs(600));
        store.hold_peer_key(&peer.id, &a).await.unwrap();
        let kept = &store.held_peer_keys(&peer.id).await.unwrap()[0];
        assert_eq!((kept.first_seen, kept.last_seen), (first, first));
        store
            .clock()
            .advance(std::time::Duration::from_secs(SEEN_EVERY as u64));
        store.hold_peer_key(&peer.id, &a).await.unwrap();
        let kept = &store.held_peer_keys(&peer.id).await.unwrap()[0];
        assert_eq!((kept.first_seen, kept.last_seen), (first, store.now()));

        store
            .clock()
            .advance(std::time::Duration::from_secs(HELD_FOR as u64));
        assert!(store.held_peer_keys(&peer.id).await.unwrap().is_empty());
        assert!(matches!(
            store.confirm_peer_key(&peer.id, &a).await,
            Err(PeerError::KeyNotHeld)
        ));
    }

    #[tokio::test]
    async fn an_unpaired_server_s_key_is_neither_held_nor_confirmed() {
        let store = test_store("fed-key-unpaired").await;
        let peer = store.add_peer(sb(&[]), "bob").await.unwrap();
        store.hold_peer_key(&peer.id, &SB_NEW_KEY).await.unwrap();
        store.revoke_peer(&peer.id).await.unwrap();
        assert!(store.held_peer_keys(&peer.id).await.unwrap().is_empty());
        assert!(matches!(
            store.confirm_peer_key(&peer.id, &SB_NEW_KEY).await,
            Err(PeerError::NoSuchPeer(_))
        ));
        assert!(matches!(
            store.reject_peer_key(&peer.id, &SB_NEW_KEY).await,
            Err(PeerError::NoSuchPeer(_))
        ));
        assert_eq!(
            store.hold_peer_key(&peer.id, &SB_NEW_KEY).await.unwrap(),
            KeyHold::NoPeer
        );
        assert!(store.held_peer_keys(&peer.id).await.unwrap().is_empty());
    }

    /// A key that is already another live pair's is not moved onto this
    /// one.
    #[tokio::test]
    async fn a_held_key_that_is_another_pair_s_is_not_confirmed() {
        let store = test_store("fed-key-taken").await;
        let peer = store.add_peer(sb(&[]), "bob").await.unwrap();
        store
            .add_peer(
                NewPeer {
                    server_id: &sid("aaaaaaaaaaaaaaaa"),
                    endpoint_id: &SB_NEW_KEY,
                    ..sb(&[])
                },
                "bob",
            )
            .await
            .unwrap();
        store.hold_peer_key(&peer.id, &SB_NEW_KEY).await.unwrap();
        assert!(matches!(
            store.confirm_peer_key(&peer.id, &SB_NEW_KEY).await,
            Err(PeerError::AlreadyPaired)
        ));
    }

    /// Two servers redeem a one-use invite at once: exactly one pairs, and
    /// the other is told the invite is used.
    #[tokio::test]
    async fn two_redemptions_of_a_one_use_invite_at_once_pair_one() {
        let store = with_invite("fed-race-two", InviteKind::Federation, 1).await;
        let (k1, k2) = (key(1), key(2));
        let first = NewPeer {
            server_id: &sid("aaaaaaaaaaaaaaaa"),
            endpoint_id: &k1,
            ..sb(&[])
        };
        let second = NewPeer {
            server_id: &sid("bbbbbbbbbbbbbbbb"),
            endpoint_id: &k2,
            ..sb(&[])
        };
        let (one, two) = tokio::join!(
            store.pair_by_invite("h1", first),
            store.pair_by_invite("h1", second)
        );
        let outcomes = [one.unwrap(), two.unwrap()];
        let paired = outcomes
            .iter()
            .filter(|o| matches!(o, PairRedeemed::Paired(_)))
            .count();
        assert_eq!(paired, 1, "{outcomes:?}");
        assert!(
            outcomes.contains(&PairRedeemed::Refused(InviteState::Exhausted)),
            "{outcomes:?}"
        );
        assert_eq!(store.federation_peers().await.unwrap().len(), 1);
    }

    /// A redemption racing the invite's revocation pairs, or makes
    /// nothing: never a pair without its use, nor a use without its pair.
    #[tokio::test]
    async fn a_redemption_racing_a_revocation_pairs_whole_or_not_at_all() {
        let store = with_invite("fed-race-revoke", InviteKind::Federation, 2).await;
        let invite = store.live_invites().await.unwrap()[0].id.clone();
        let (redeemed, revoked) = tokio::join!(
            store.pair_by_invite("h1", sb(&[])),
            store.revoke_invite(&invite)
        );
        revoked.unwrap();
        let peers = store.federation_peers().await.unwrap();
        let uses_left: i64 = sqlx::query_scalar("SELECT uses_left FROM invites WHERE id = ?1")
            .bind(&invite)
            .fetch_one(&store.pool)
            .await
            .unwrap();
        match redeemed.unwrap() {
            PairRedeemed::Paired(peer) => {
                assert_eq!(peers, [*peer]);
                assert_eq!(uses_left, 1);
            }
            other => {
                assert_eq!(other, PairRedeemed::Refused(InviteState::Invalid));
                assert!(peers.is_empty());
                assert_eq!(uses_left, 2);
            }
        }
    }
}
