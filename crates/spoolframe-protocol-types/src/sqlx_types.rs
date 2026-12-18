//! SQLite columns of the ids (feature `sqlx`): each is stored as the text
//! it is on the wire, the same text the stores bound with `to_string()`
//! before the type existed, so no row and no migration changes. A column
//! that does not parse fails its row's decode.

use sqlx::encode::IsNull;
use sqlx::error::BoxDynError;
use sqlx::sqlite::{Sqlite, SqliteArgumentsBuffer, SqliteTypeInfo, SqliteValueRef};

use crate::federation::TokenScope;
use crate::{
    CredentialId, DiagnosticsId, DownloadId, EndpointKey, InviteId, PlaylistId, SubtitleDownloadId,
    UserId,
};

spoolframe_types::text_column!(
    UserId,
    PlaylistId,
    DownloadId,
    InviteId,
    DiagnosticsId,
    CredentialId,
    SubtitleDownloadId,
);

/// A key's column, written as lowercase hex. Read as any text a store
/// could have kept for a key before the type existed: the spellings iroh
/// reads, and hex in either case, as links and records carried it.
impl sqlx::Type<Sqlite> for EndpointKey {
    fn type_info() -> SqliteTypeInfo {
        <String as sqlx::Type<Sqlite>>::type_info()
    }
}

impl sqlx::Encode<'_, Sqlite> for EndpointKey {
    fn encode_by_ref(&self, buf: &mut SqliteArgumentsBuffer) -> Result<IsNull, BoxDynError> {
        <String as sqlx::Encode<Sqlite>>::encode(self.to_string(), buf)
    }
}

impl<'r> sqlx::Decode<'r, Sqlite> for EndpointKey {
    fn decode(value: SqliteValueRef<'r>) -> Result<Self, BoxDynError> {
        let text = <&str as sqlx::Decode<Sqlite>>::decode(value)?;
        Ok(text.parse().or_else(|_| EndpointKey::from_hex(text))?)
    }
}

/// Why a scope column is not one this build writes.
#[derive(Debug, thiserror::Error)]
#[error("{0:?} is not a token scope: play or download")]
struct UnknownScope(String);

/// `play` or `download`, its wire name. [`TokenScope::Unknown`] is what a
/// newer peer's scope decodes to, and is refused before a token is
/// minted: storing it is a bug, and so is a row with any other text.
impl sqlx::Type<Sqlite> for TokenScope {
    fn type_info() -> SqliteTypeInfo {
        <String as sqlx::Type<Sqlite>>::type_info()
    }
}

impl sqlx::Encode<'_, Sqlite> for TokenScope {
    fn encode_by_ref(&self, buf: &mut SqliteArgumentsBuffer) -> Result<IsNull, BoxDynError> {
        match self {
            TokenScope::Play | TokenScope::Download => {
                <&str as sqlx::Encode<Sqlite>>::encode(self.name(), buf)
            }
            TokenScope::Unknown => Err(Box::new(UnknownScope(self.name().to_owned()))),
        }
    }
}

impl<'r> sqlx::Decode<'r, Sqlite> for TokenScope {
    fn decode(value: SqliteValueRef<'r>) -> Result<Self, BoxDynError> {
        match <&str as sqlx::Decode<Sqlite>>::decode(value)? {
            "play" => Ok(TokenScope::Play),
            "download" => Ok(TokenScope::Download),
            other => Err(Box::new(UnknownScope(other.to_owned()))),
        }
    }
}

#[cfg(test)]
mod tests {
    use sqlx::{Connection, Row, SqliteConnection};

    use super::*;
    use crate::ServerId;

    async fn memory() -> SqliteConnection {
        SqliteConnection::connect("sqlite::memory:").await.unwrap()
    }

    const HEX: &str = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20";

    /// What the stores bound before: the text, as `to_string()` wrote it.
    #[tokio::test]
    async fn each_is_stored_as_its_text() {
        let mut db = memory().await;
        let key: EndpointKey = HEX.parse().unwrap();
        let server = ServerId::parse("mzxw6ytbojtg633c").unwrap();
        let row = sqlx::query("SELECT typeof(?1), ?1, ?2, ?3, ?4")
            .bind(key)
            .bind(&server)
            .bind(UserId::from("local:7"))
            .bind(TokenScope::Download)
            .fetch_one(&mut db)
            .await
            .unwrap();
        assert_eq!(row.get::<String, _>(0), "text");
        assert_eq!(row.get::<String, _>(1), HEX);
        assert_eq!(row.get::<String, _>(2), "mzxw6ytbojtg633c");
        assert_eq!(row.get::<String, _>(3), "local:7");
        assert_eq!(row.get::<String, _>(4), "download");
    }

    #[tokio::test]
    async fn each_reads_back_what_it_wrote() {
        let mut db = memory().await;
        let key: EndpointKey = HEX.parse().unwrap();
        let row = sqlx::query("SELECT ?1, ?2, ?3")
            .bind(key)
            .bind(TokenScope::Play)
            .bind(PlaylistId::from("0190a1b2"))
            .fetch_one(&mut db)
            .await
            .unwrap();
        assert_eq!(row.get::<EndpointKey, _>(0), key);
        assert_eq!(row.get::<TokenScope, _>(1), TokenScope::Play);
        assert_eq!(row.get::<PlaylistId, _>(2), PlaylistId::from("0190a1b2"));
    }

    /// A key some older writer stored in uppercase still reads.
    #[tokio::test]
    async fn an_uppercase_key_reads() {
        let mut db = memory().await;
        let row = sqlx::query("SELECT ?1")
            .bind(HEX.to_ascii_uppercase())
            .fetch_one(&mut db)
            .await
            .unwrap();
        assert_eq!(row.get::<EndpointKey, _>(0), HEX.parse().unwrap());
    }

    #[tokio::test]
    async fn a_column_that_does_not_parse_fails_the_decode() {
        let mut db = memory().await;
        let row = sqlx::query("SELECT 'zz', 'MZXW6YTBOJTG633C', 'unknown'")
            .fetch_one(&mut db)
            .await
            .unwrap();
        assert!(row.try_get::<EndpointKey, _>(0).is_err());
        assert!(row.try_get::<ServerId, _>(1).is_err());
        assert!(row.try_get::<TokenScope, _>(2).is_err());
    }

    #[tokio::test]
    async fn an_unknown_scope_is_not_stored() {
        let mut db = memory().await;
        let stored = sqlx::query("SELECT ?1")
            .bind(TokenScope::Unknown)
            .fetch_one(&mut db)
            .await;
        assert!(stored.is_err());
    }
}
