//! A server's id: [`spoolframe_types::server_id`], where a federated
//! [`spoolframe_types::MediaId`] can name its origin by it. Re-exported
//! here at the path it always had.

pub use spoolframe_types::server_id::{
    APP_RP_DOMAIN, InvalidServerId, SERVER_ID_BYTES, SERVER_ID_LEN, ServerId,
};

#[cfg(test)]
mod tests {
    use super::*;

    /// The wire is unchanged: a field typed `ServerId` encodes as the
    /// `String` it replaces, and each decodes the other's bytes.
    #[test]
    fn it_encodes_as_the_string_did() {
        use crate::test_codec::{decode, encode};

        #[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
        struct Old {
            server_id: String,
        }
        #[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
        struct New {
            server_id: ServerId,
        }
        let old = Old {
            server_id: "mzxw6ytbojtg633c".into(),
        };
        let new = New {
            server_id: ServerId::parse("mzxw6ytbojtg633c").unwrap(),
        };
        assert_eq!(encode(&new).unwrap(), encode(&old).unwrap());
        assert_eq!(decode::<New>(&encode(&old).unwrap()).unwrap(), new);
        assert_eq!(decode::<Old>(&encode(&new).unwrap()).unwrap(), old);
        let upper = Old {
            server_id: "MZXW6YTBOJTG633C".into(),
        };
        assert!(decode::<New>(&encode(&upper).unwrap()).is_err());
    }
}
