//! The ids the protocol carries as opaque text: a type per identity, so a
//! playlist's id cannot be passed where a download's is wanted, without
//! saying anything about the text inside.
//!
//! None is validated. The server makes each in its own format (a v7 UUID,
//! 32 random hex digits, a passkey's base64url credential id), older rows
//! keep older formats, and a request naming one that does not exist is
//! answered `NotFound` today: a stricter decode would answer something
//! else. On the wire each is the `String` it replaces (`#[serde(transparent)]`).

/// An id held as opaque text: `$name(String)`, `#[serde(transparent)]`,
/// built from any text and compared with text either way round. Exported
/// for the kernel's store-only ids, which are kept the same way; the caller
/// needs `serde` itself.
#[doc(hidden)]
#[macro_export]
macro_rules! opaque_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(
            Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, ::serde::Serialize, ::serde::Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(::std::string::String);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub fn into_string(self) -> ::std::string::String {
                self.0
            }
        }

        impl ::std::convert::From<::std::string::String> for $name {
            fn from(id: ::std::string::String) -> Self {
                Self(id)
            }
        }

        impl ::std::convert::From<&str> for $name {
            fn from(id: &str) -> Self {
                Self(::std::borrow::ToOwned::to_owned(id))
            }
        }

        impl ::std::str::FromStr for $name {
            type Err = ::std::convert::Infallible;

            fn from_str(id: &str) -> ::std::result::Result<Self, ::std::convert::Infallible> {
                ::std::result::Result::Ok(Self::from(id))
            }
        }

        impl ::std::convert::From<$name> for ::std::string::String {
            fn from(id: $name) -> ::std::string::String {
                id.0
            }
        }

        impl ::std::convert::AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.write_str(&self.0)
            }
        }

        // The text a client or a store still holds compares with the
        // id without a copy, either way round.
        impl ::std::cmp::PartialEq<str> for $name {
            fn eq(&self, other: &str) -> bool {
                self.0 == other
            }
        }

        impl ::std::cmp::PartialEq<&str> for $name {
            fn eq(&self, other: &&str) -> bool {
                self.0 == *other
            }
        }

        impl ::std::cmp::PartialEq<::std::string::String> for $name {
            fn eq(&self, other: &::std::string::String) -> bool {
                &self.0 == other
            }
        }

        impl ::std::cmp::PartialEq<$name> for str {
            fn eq(&self, other: &$name) -> bool {
                self == other.0
            }
        }

        impl ::std::cmp::PartialEq<$name> for &str {
            fn eq(&self, other: &$name) -> bool {
                *self == other.0
            }
        }

        impl ::std::cmp::PartialEq<$name> for ::std::string::String {
            fn eq(&self, other: &$name) -> bool {
                *self == other.0
            }
        }
    };
}

opaque_id!(
    /// A user as the protocol names one: a principal's text
    /// (`local:<uuid>`, `portable:<hex>`, `remote:<server id>:<uuid>`),
    /// or a paired server's user as a bare UUID. Opaque to clients: one
    /// may still hold a `local:<number>` id from an older server, and a
    /// reply carrying it must still decode. The server parses it into its
    /// own principal type where it acts on one.
    UserId
);

opaque_id!(
    /// A playlist.
    PlaylistId
);

opaque_id!(
    /// A download, of this server or a paired one.
    DownloadId
);

opaque_id!(
    /// An invite, as the admin lists and revokes them.
    InviteId
);

opaque_id!(
    /// A subtitle downloaded for an item: the server's own id, its file's
    /// name, as a device removes it by.
    SubtitleDownloadId
);

opaque_id!(
    /// A diagnostics report a device sent.
    DiagnosticsId
);

opaque_id!(
    /// A passkey's credential id, base64url as WebAuthn writes it.
    CredentialId
);

opaque_id!(
    /// One invocation a client may retry (an `RpcRequest`'s operation, in
    /// `spoolframe-protocol`): the server runs each once.
    OperationId
);

opaque_id!(
    /// One run of a server process: an operation of another one never
    /// runs again.
    InstanceId
);

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};

    use super::*;
    use crate::test_codec::{decode, encode};

    /// The wire is unchanged: each encodes as the `String` it replaces,
    /// and each decodes the other's bytes, the empty string too.
    #[test]
    fn each_encodes_as_the_string_did() {
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct Old {
            user_id: String,
            id: String,
        }
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct New {
            user_id: UserId,
            id: InviteId,
        }
        for (user, id) in [
            ("local:0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b", "x"),
            ("local:7", ""),
        ] {
            let old = Old {
                user_id: user.into(),
                id: id.into(),
            };
            let new = New {
                user_id: user.into(),
                id: id.into(),
            };
            assert_eq!(encode(&new).unwrap(), encode(&old).unwrap());
            assert_eq!(decode::<New>(&encode(&old).unwrap()).unwrap(), new);
            assert_eq!(decode::<Old>(&encode(&new).unwrap()).unwrap(), old);
        }
    }

    #[test]
    fn the_text_is_kept_as_it_is() {
        let id = PlaylistId::from("0190A1B2 anything");
        assert_eq!(id.as_str(), "0190A1B2 anything");
        assert_eq!(id.to_string(), "0190A1B2 anything");
        assert_eq!(String::from(id), "0190A1B2 anything");
    }
}
