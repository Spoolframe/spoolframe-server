//! A [`Principal`] as a SQLite column: its text (`local:<uuid>`,
//! `portable:<hex>`, `remote:<server id>:<uuid>`), as the stores bound it
//! with `to_string()` before, so no row changes. A row whose principal
//! does not parse (an id from before migration 0012) fails its decode;
//! every principal column is checked for one on the dev server before a
//! store reads it typed.

use sqlx::encode::IsNull;
use sqlx::error::BoxDynError;
use sqlx::sqlite::{Sqlite, SqliteArgumentsBuffer, SqliteTypeInfo, SqliteValueRef};

use crate::principal::Principal;

impl sqlx::Type<Sqlite> for Principal {
    fn type_info() -> SqliteTypeInfo {
        <String as sqlx::Type<Sqlite>>::type_info()
    }
}

impl sqlx::Encode<'_, Sqlite> for Principal {
    fn encode_by_ref(&self, buf: &mut SqliteArgumentsBuffer) -> Result<IsNull, BoxDynError> {
        <String as sqlx::Encode<Sqlite>>::encode(self.to_string(), buf)
    }
}

impl<'r> sqlx::Decode<'r, Sqlite> for Principal {
    fn decode(value: SqliteValueRef<'r>) -> Result<Self, BoxDynError> {
        Ok(<&str as sqlx::Decode<Sqlite>>::decode(value)?.parse()?)
    }
}

#[cfg(test)]
mod tests {
    use sqlx::{Connection, Row, SqliteConnection};

    use super::*;
    use crate::store::users::LocalUserId;

    #[tokio::test]
    async fn a_principal_is_stored_as_its_text_and_read_back() {
        let mut db = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        let principal = Principal::LocalUser(LocalUserId::from_uuid(uuid::Uuid::from_u128(7)));
        let row = sqlx::query("SELECT ?1")
            .bind(principal)
            .fetch_one(&mut db)
            .await
            .unwrap();
        assert_eq!(
            row.get::<String, _>(0),
            "local:00000000-0000-0000-0000-000000000007"
        );
        assert_eq!(row.get::<Principal, _>(0), principal);
    }

    /// A user id from before migration 0012.
    #[tokio::test]
    async fn a_numbered_local_user_does_not_read() {
        let mut db = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        let row = sqlx::query("SELECT 'local:7'")
            .fetch_one(&mut db)
            .await
            .unwrap();
        assert!(row.try_get::<Principal, _>(0).is_err());
    }
}
