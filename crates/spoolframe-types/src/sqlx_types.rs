//! SQLite columns of the ids (feature `sqlx`): each is stored as the text
//! it is on the wire, the same text the stores bound with `to_string()`
//! before, so no row and no migration changes. A column that does not
//! parse fails its row's decode.

use sqlx::encode::IsNull;
use sqlx::error::BoxDynError;
use sqlx::sqlite::{Sqlite, SqliteArgumentsBuffer, SqliteTypeInfo, SqliteValueRef};

use crate::{ArtworkId, ExternalId, LibraryId, MediaId, PersonId, ServerId};

/// SQLite columns of `$name`s: each stored as its `Display` text and read
/// back with `FromStr`, a column that does not parse failing the row's
/// decode. Exported for the crates above whose ids are kept the same way
/// (`spoolframe-protocol-types`, the kernel's stores); the caller needs
/// `sqlx` itself.
#[doc(hidden)]
#[macro_export]
macro_rules! text_column {
    ($($name:ty),* $(,)?) => {$(
        impl ::sqlx::Type<::sqlx::Sqlite> for $name {
            fn type_info() -> ::sqlx::sqlite::SqliteTypeInfo {
                <::std::string::String as ::sqlx::Type<::sqlx::Sqlite>>::type_info()
            }
        }

        impl ::sqlx::Encode<'_, ::sqlx::Sqlite> for $name {
            fn encode_by_ref(
                &self,
                buf: &mut ::sqlx::sqlite::SqliteArgumentsBuffer,
            ) -> ::std::result::Result<::sqlx::encode::IsNull, ::sqlx::error::BoxDynError> {
                <::std::string::String as ::sqlx::Encode<::sqlx::Sqlite>>::encode(
                    ::std::string::ToString::to_string(self),
                    buf,
                )
            }
        }

        impl<'r> ::sqlx::Decode<'r, ::sqlx::Sqlite> for $name {
            fn decode(
                value: ::sqlx::sqlite::SqliteValueRef<'r>,
            ) -> ::std::result::Result<Self, ::sqlx::error::BoxDynError> {
                ::std::result::Result::Ok(
                    <&str as ::sqlx::Decode<::sqlx::Sqlite>>::decode(value)?.parse()?,
                )
            }
        }
    )*};
}

text_column!(
    MediaId, LibraryId, ArtworkId, PersonId, ServerId, ExternalId
);

/// `human`, `machine_translated` or `ai`, as the wire names them. Any other
/// text is [`SubtitleOrigin::Human`], as an origin this build does not know
/// is on the wire: no row is refused.
impl sqlx::Type<Sqlite> for crate::SubtitleOrigin {
    fn type_info() -> SqliteTypeInfo {
        <String as sqlx::Type<Sqlite>>::type_info()
    }
}

impl sqlx::Encode<'_, Sqlite> for crate::SubtitleOrigin {
    fn encode_by_ref(&self, buf: &mut SqliteArgumentsBuffer) -> Result<IsNull, BoxDynError> {
        let text = match self {
            crate::SubtitleOrigin::MachineTranslated => "machine_translated",
            crate::SubtitleOrigin::Ai => "ai",
            crate::SubtitleOrigin::Human => "human",
        };
        <&str as sqlx::Encode<Sqlite>>::encode(text, buf)
    }
}

impl<'r> sqlx::Decode<'r, Sqlite> for crate::SubtitleOrigin {
    fn decode(value: SqliteValueRef<'r>) -> Result<Self, BoxDynError> {
        Ok(match <&str as sqlx::Decode<Sqlite>>::decode(value)? {
            "machine_translated" => Self::MachineTranslated,
            "ai" => Self::Ai,
            _ => Self::Human,
        })
    }
}

#[cfg(test)]
mod tests {
    use sqlx::{Connection, Row, SqliteConnection};

    use super::*;

    #[tokio::test]
    async fn a_subtitle_origin_is_its_wire_name_and_an_unknown_one_is_human() {
        let mut db = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        let row = sqlx::query("SELECT ?1, 'ai', 'something newer'")
            .bind(crate::SubtitleOrigin::MachineTranslated)
            .fetch_one(&mut db)
            .await
            .unwrap();
        assert_eq!(
            (
                row.get::<String, _>(0),
                row.get::<crate::SubtitleOrigin, _>(0),
                row.get::<crate::SubtitleOrigin, _>(1),
                row.get::<crate::SubtitleOrigin, _>(2),
            ),
            (
                "machine_translated".to_owned(),
                crate::SubtitleOrigin::MachineTranslated,
                crate::SubtitleOrigin::Ai,
                crate::SubtitleOrigin::Human,
            )
        );
    }

    #[tokio::test]
    async fn an_id_is_stored_as_its_text_and_read_back() {
        let mut db = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        let item: MediaId = "plex:movie:42".parse().unwrap();
        let library: LibraryId = "plex:1".parse().unwrap();
        let row = sqlx::query("SELECT typeof(?1), ?1, ?2")
            .bind(&item)
            .bind(&library)
            .fetch_one(&mut db)
            .await
            .unwrap();
        assert_eq!(row.get::<String, _>(0), "text");
        assert_eq!(row.get::<String, _>(1), "plex:movie:42");
        assert_eq!(row.get::<MediaId, _>(1), item);
        assert_eq!(row.get::<LibraryId, _>(2), library);
    }

    #[tokio::test]
    async fn a_column_that_does_not_parse_fails_the_decode() {
        let mut db = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        let row = sqlx::query("SELECT 'nonsense'")
            .fetch_one(&mut db)
            .await
            .unwrap();
        assert!(row.try_get::<MediaId, _>(0).is_err());
    }
}
