//! An endpoint's key: the Ed25519 public key a server or a device is
//! dialed, pinned and proven by, as iroh's `EndpointId` carries it.
//!
//! On the wire it is text, 64 lowercase hex digits, as iroh prints it; two
//! fields carry the 32 bytes instead, through [`bytes`]. Text is read as
//! iroh-base 1.6 reads an `EndpointId`, and no more loosely: 64 lowercase
//! hex digits, or 52 base32 digits in either case. Every link, record and
//! request that carries a key was read by iroh before this type, so a
//! spelling it took (a base32 pin an app saved) still reads, and one it
//! refused (uppercase hex) is still refused. It is always written as
//! lowercase hex.
//!
//! The shape is all that is checked: whether the bytes are a point on the
//! curve is iroh's question, asked where a key is dialed or verified.
//! Named apart from `iroh::EndpointId` so that a `use` of both never
//! shadows one with the other.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::fingerprint;

/// Bytes in an endpoint key.
pub const ENDPOINT_KEY_LEN: usize = 32;

/// An endpoint's public key, as [`EndpointKey::from_str`] read it or as
/// iroh gave its bytes.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct EndpointKey([u8; ENDPOINT_KEY_LEN]);

/// Why a string is not an endpoint key.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{input:?} is not an endpoint key: 64 lowercase hex digits or 52 base32 digits")]
pub struct InvalidEndpointKey {
    input: String,
}

impl InvalidEndpointKey {
    /// The text that was refused.
    pub fn input(&self) -> &str {
        &self.input
    }
}

impl EndpointKey {
    pub const fn from_bytes(bytes: [u8; ENDPOINT_KEY_LEN]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; ENDPOINT_KEY_LEN] {
        &self.0
    }

    /// 64 hex digits in either case, and nothing else: how links (an
    /// invite's, a device sign-in's, an app link's), a DNS record and a
    /// phone's paired servers carry a key, which read it so before this
    /// type (uppercase too, never base32). Text everywhere else is read
    /// with [`EndpointKey::from_str`], as iroh reads it.
    pub fn from_hex(text: &str) -> Result<Self, InvalidEndpointKey> {
        let mut key = [0u8; ENDPOINT_KEY_LEN];
        if text.len() != 2 * ENDPOINT_KEY_LEN {
            return Err(InvalidEndpointKey {
                input: text.to_owned(),
            });
        }
        data_encoding::HEXLOWER_PERMISSIVE
            .decode_mut(text.as_bytes(), &mut key)
            .map_err(|_| InvalidEndpointKey {
                input: text.to_owned(),
            })?;
        Ok(Self(key))
    }

    /// The code a person compares before pinning this key
    /// ([`fingerprint::fingerprint`]).
    pub fn fingerprint(&self) -> String {
        fingerprint::fingerprint(&self.0)
    }
}

impl FromStr for EndpointKey {
    type Err = InvalidEndpointKey;

    /// As iroh-base 1.6's `decode_base32_hex`: 64 characters are lowercase
    /// hex (`HEXLOWER`), anything else is base32 without padding, read in
    /// either case, that decodes to exactly 32 bytes.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let refused = || InvalidEndpointKey {
            input: s.to_owned(),
        };
        let mut key = [0u8; ENDPOINT_KEY_LEN];
        if s.len() == 2 * ENDPOINT_KEY_LEN {
            data_encoding::HEXLOWER
                .decode_mut(s.as_bytes(), &mut key)
                .map_err(|_| refused())?;
        } else {
            let upper = s.to_ascii_uppercase();
            if data_encoding::BASE32_NOPAD.decode_len(upper.len()) != Ok(ENDPOINT_KEY_LEN) {
                return Err(refused());
            }
            data_encoding::BASE32_NOPAD
                .decode_mut(upper.as_bytes(), &mut key)
                .map_err(|_| refused())?;
        }
        Ok(Self(key))
    }
}

impl TryFrom<String> for EndpointKey {
    type Error = InvalidEndpointKey;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl TryFrom<&str> for EndpointKey {
    type Error = InvalidEndpointKey;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<[u8; ENDPOINT_KEY_LEN]> for EndpointKey {
    fn from(bytes: [u8; ENDPOINT_KEY_LEN]) -> Self {
        Self(bytes)
    }
}

impl From<EndpointKey> for [u8; ENDPOINT_KEY_LEN] {
    fn from(key: EndpointKey) -> Self {
        key.0
    }
}

impl From<EndpointKey> for String {
    fn from(key: EndpointKey) -> String {
        key.to_string()
    }
}

/// Lowercase hex, as iroh prints an `EndpointId`.
impl fmt::Display for EndpointKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for EndpointKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "EndpointKey({self})")
    }
}

/// `#[serde(with = "endpoint_key::bytes")]`: the key as a CBOR byte
/// string of 32 bytes, for the fields that carried `[u8; 32]` with
/// `serde_bytes`.
pub mod bytes {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::{ENDPOINT_KEY_LEN, EndpointKey};

    pub fn serialize<S: Serializer>(key: &EndpointKey, serializer: S) -> Result<S::Ok, S::Error> {
        serde_bytes::Bytes::new(&key.0).serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<EndpointKey, D::Error> {
        serde_bytes::ByteArray::<ENDPOINT_KEY_LEN>::deserialize(deserializer)
            .map(|bytes| EndpointKey(bytes.into_array()))
    }
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};

    use super::*;
    use crate::test_codec::{decode, encode};

    const HEX: &str = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20";

    fn key() -> EndpointKey {
        EndpointKey::from_bytes(std::array::from_fn(|i| i as u8 + 1))
    }

    #[test]
    fn it_reads_and_writes_hex() {
        assert_eq!(HEX.parse::<EndpointKey>(), Ok(key()));
        assert_eq!(key().to_string(), HEX);
    }

    /// The same bytes as [`HEX`], in base32 as iroh-base reads it.
    const BASE32: &str = "AEBAGBAFAYDQQCIKBMGA2DQPCAIREEYUCULBOGAZDINRYHI6D4QA";

    /// iroh read uppercase hex as not a key, so a key in uppercase is
    /// refused as it was before this type.
    #[test]
    fn uppercase_hex_is_refused_as_iroh_refused_it() {
        let upper = HEX.to_ascii_uppercase();
        assert_eq!(upper.parse::<EndpointKey>().unwrap_err().input(), upper);
    }

    /// iroh read base32 in either case, and an app could pin and save a key
    /// so spelled; it reads, and is written as hex.
    #[test]
    fn base32_in_either_case_is_read_and_written_as_hex() {
        for text in [BASE32.to_owned(), BASE32.to_ascii_lowercase()] {
            let key: EndpointKey = text.parse().unwrap();
            assert_eq!(key, self::key());
            assert_eq!(key.to_string(), HEX);
        }
    }

    /// A link's or a record's key: hex in either case, never base32.
    #[test]
    fn a_link_s_key_is_hex_in_either_case() {
        assert_eq!(EndpointKey::from_hex(HEX), Ok(key()));
        assert_eq!(EndpointKey::from_hex(&HEX.to_ascii_uppercase()), Ok(key()));
        for bad in [BASE32, &HEX[..62], "", &format!("{}zz", &HEX[..62])] {
            assert!(EndpointKey::from_hex(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn what_is_not_hex_or_base32_of_32_bytes_is_refused() {
        for bad in [
            "",
            &HEX[..62],
            &format!("{HEX}00"),
            &format!("{}zz", &HEX[..62]),
            &format!("+{}", &HEX[1..]),
            // 64 bytes, not 64 characters.
            &format!("é{}", &HEX[2..]),
            // Base32 one digit short or long, and with padding.
            &BASE32[..51],
            &format!("{BASE32}A"),
            &format!("{BASE32}===="),
            // The last digit's spare bits set: base32 iroh refused.
            &format!("{}B", &BASE32[..51]),
        ] {
            let refused = bad.parse::<EndpointKey>().unwrap_err();
            assert_eq!(refused.input(), bad);
        }
    }

    #[test]
    fn the_fingerprint_is_the_hex_ones() {
        for (hex, expected) in fingerprint::TEST_VECTORS {
            let key: EndpointKey = hex.parse().unwrap();
            assert_eq!(key.fingerprint(), expected);
        }
    }

    /// The wire is unchanged: a field typed `EndpointKey` encodes as the
    /// `String` it replaces, and each decodes the other's bytes.
    #[test]
    fn as_text_it_encodes_as_the_string_did() {
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct Old {
            endpoint_id: String,
        }
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct New {
            endpoint_id: EndpointKey,
        }
        let old = Old {
            endpoint_id: HEX.into(),
        };
        let new = New { endpoint_id: key() };
        assert_eq!(encode(&new).unwrap(), encode(&old).unwrap());
        assert_eq!(decode::<New>(&encode(&old).unwrap()).unwrap(), new);
        assert_eq!(decode::<Old>(&encode(&new).unwrap()).unwrap(), old);
    }

    #[test]
    fn a_message_with_a_bad_key_does_not_decode() {
        #[derive(Serialize)]
        struct Old {
            endpoint_id: String,
        }
        #[derive(Deserialize, Debug)]
        #[allow(dead_code, reason = "decoded to be refused")]
        struct New {
            endpoint_id: EndpointKey,
        }
        let bytes = encode(&Old {
            endpoint_id: "not a key".into(),
        })
        .unwrap();
        assert!(decode::<New>(&bytes).is_err());
    }

    /// The byte-string fields too: `bytes` encodes as `serde_bytes` on a
    /// `[u8; 32]` did.
    #[test]
    fn as_bytes_it_encodes_as_serde_bytes_did() {
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct Old {
            #[serde(with = "serde_bytes")]
            server: [u8; 32],
        }
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct New {
            #[serde(with = "bytes")]
            server: EndpointKey,
        }
        let old = Old {
            server: *key().as_bytes(),
        };
        let new = New { server: key() };
        assert_eq!(encode(&new).unwrap(), encode(&old).unwrap());
        assert_eq!(decode::<New>(&encode(&old).unwrap()).unwrap(), new);
        assert_eq!(decode::<Old>(&encode(&new).unwrap()).unwrap(), old);
    }
}
