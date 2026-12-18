//! The media path: what the client protocol carries for playing a
//! paired server's item.
//!
//! The device, not its home server, decides how it plays an item of a
//! paired server (the item's server). It asks the home server where the
//! item's server is (`RemoteHints`) and dials it with a short budget. If it
//! gets through, it asks the home server for a token for itself
//! (`RemoteGrant`). If not, it plays the item from the home server
//! (`StartPlayback` of the `fed:` id), which plays from the item's server
//! in its own name and on to the device.
//!
//! The item's server mints the token for one of the home server's users
//! ([`super::TokenGranted`]). Whoever plays redeems it on the item's
//! server's own `spoolframe/client/1` (`Request::RedeemPlayToken`): the
//! device itself when it can reach that server (direct), or the home
//! server, which plays on to the device (proxy). Either way the item's
//! server answers with a session that opens that one item's playback and
//! its controls, and nothing else; `spoolframe/federation/1` carries no
//! media.
//!
//! Experimental ([`crate::experimental::FEDERATION`]): used only by a
//! client that names the feature, without a `PROTOCOL_VERSION` bump.

use std::fmt;

use serde::{Deserialize, Serialize};
use spoolframe_types::MediaId;

use super::TokenScope;
use crate::{DownloadId, EndpointKey, ServerId, SessionId};

/// A play or download token a paired server minted (`TokenGranted`), as
/// it is redeemed (`RedeemPlayToken`, `RedeemDownloadToken`). A credential
/// until it is used: no `Display`, and its `Debug` keeps it out of logs.
/// On the wire, the text it is.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FederationToken(String);

impl FederationToken {
    /// The token's text, to send or to hash. Named so that a read is
    /// deliberate.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl From<String> for FederationToken {
    fn from(token: String) -> Self {
        Self(token)
    }
}

impl From<&str> for FederationToken {
    fn from(token: &str) -> Self {
        Self(token.to_owned())
    }
}

impl fmt::Debug for FederationToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FederationToken(<redacted>)")
    }
}

/// `RedeemPlayToken`: a play token, redeemed on the server that minted it.
/// The token's `Debug` keeps it out of logs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedeemPlayToken {
    pub token: FederationToken,
}

/// What a redeemed play token opened (`Reply::PlayTokenRedeemed`). The
/// session's `Debug` keeps it out of logs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayTokenRedeemed {
    /// The session to name in `StartPlayback` and the playback's
    /// controls: bound to the endpoint that redeemed it, and kept while
    /// it is used. It reaches nothing else.
    pub session: SessionId,
    /// The item it opens, by this server's own id.
    pub item: MediaId,
    pub scope: TokenScope,
}

/// Where a paired server is, as its pair keeps it (`RemoteHints`): what a
/// device dials it at. The home server's own record of the item's server,
/// from the pairing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteHints {
    /// The item's server's id.
    pub server_id: ServerId,
    /// The item's server's endpoint id: the key the device pins for the
    /// dial.
    pub endpoint_id: EndpointKey,
    /// `ip:port` addresses the item's server was paired at.
    #[serde(default)]
    pub addrs: Vec<String>,
    /// Relay URLs the item's server named.
    #[serde(default)]
    pub relays: Vec<String>,
    /// Whether the home server holds a connection to the item's server
    /// now. With none, it dials that server first, and waits for it at
    /// most about 5 s. Offline, a grant is refused (`OriginOffline`).
    pub online: bool,
}

/// The item's server's token for the device (`RemoteGrant`): redeem it on
/// that server's `client/1` (`RedeemPlayToken`) from the device that
/// asked.
/// The token's `Debug` keeps it out of logs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteGranted {
    pub token: FederationToken,
    /// The item, by the item's server's own id: what to name in
    /// `StartPlayback` on that server.
    pub item: MediaId,
    /// The item's server's endpoint id.
    pub endpoint_id: EndpointKey,
    /// When the token stops working, Unix seconds: minutes from now.
    pub expires_at: i64,
    /// For a download token (`RemoteGrant` with a `download`): the
    /// download's id on the item's server, what the device reads there
    /// (`ResourceRequest::Download`) with the session the token opens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download: Option<DownloadId>,
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};

    use super::FederationToken;
    use crate::codec::{decode, encode};

    /// The wire is unchanged: a field typed `FederationToken` encodes as
    /// the `String` it replaces, and each decodes the other's bytes.
    #[test]
    fn a_token_encodes_as_the_string_did() {
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct Old {
            token: String,
        }
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct New {
            token: FederationToken,
        }
        let old = Old {
            token: "s3cr3t".into(),
        };
        let new = New {
            token: FederationToken::from("s3cr3t".to_owned()),
        };
        assert_eq!(encode(&new).unwrap(), encode(&old).unwrap());
        assert_eq!(decode::<New>(&encode(&old).unwrap()).unwrap(), new);
        assert_eq!(decode::<Old>(&encode(&new).unwrap()).unwrap(), old);
    }

    /// `RemoteHints` and `RemoteGranted` with their ids typed are on the
    /// wire what they were with the ids as text.
    #[test]
    fn hints_and_grants_encode_as_the_strings_did() {
        use super::{RemoteGranted, RemoteHints};
        use crate::codec::same_wire;

        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct OldHints {
            server_id: String,
            endpoint_id: String,
            #[serde(default)]
            addrs: Vec<String>,
            #[serde(default)]
            relays: Vec<String>,
            online: bool,
        }
        same_wire(
            &OldHints {
                server_id: "mzxw6ytbojtg633c".into(),
                endpoint_id: "ab".repeat(32),
                addrs: vec!["203.0.113.7:7420".into()],
                relays: vec!["https://relay.example.org/".into()],
                online: true,
            },
            &RemoteHints {
                server_id: "mzxw6ytbojtg633c".parse().unwrap(),
                endpoint_id: "ab".repeat(32).parse().unwrap(),
                addrs: vec!["203.0.113.7:7420".into()],
                relays: vec!["https://relay.example.org/".into()],
                online: true,
            },
        );
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct OldGranted {
            token: String,
            item: spoolframe_types::MediaId,
            endpoint_id: String,
            expires_at: i64,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            download: Option<String>,
        }
        for download in [None, Some("cd".repeat(16))] {
            same_wire(
                &OldGranted {
                    token: "f00d".repeat(16),
                    item: "plex:movie:1".parse().unwrap(),
                    endpoint_id: "ab".repeat(32),
                    expires_at: 1_791_000_300,
                    download: download.clone(),
                },
                &RemoteGranted {
                    token: "f00d".repeat(16).into(),
                    item: "plex:movie:1".parse().unwrap(),
                    endpoint_id: "ab".repeat(32).parse().unwrap(),
                    expires_at: 1_791_000_300,
                    download: download.map(Into::into),
                },
            );
        }
    }

    #[test]
    fn its_debug_does_not_show_it() {
        let token = FederationToken::from("s3cr3t".to_owned());
        assert!(!format!("{token:?}").contains("s3cr3t"));
    }
}
