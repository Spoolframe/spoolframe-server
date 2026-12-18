//! Data the `spoolframe/client/1` messages carry, without the envelope.

use std::fmt;

use serde::{Deserialize, Serialize};
use spoolframe_types::{Item, MediaId};

/// An opaque session token from a login. It is only valid from
/// the endpoint that logged in.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(String);

impl SessionId {
    /// The token's text, to send or to keep. Named so that a read is
    /// deliberate: no `Display` or `AsRef<str>` puts it in a log line.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// What a server keys the session by: blake3 of the token, hex. Only
    /// the hash is stored.
    pub fn hash(&self) -> String {
        blake3::hash(self.0.as_bytes()).to_hex().to_string()
    }
}

impl From<String> for SessionId {
    fn from(token: String) -> Self {
        Self(token)
    }
}

impl From<&str> for SessionId {
    fn from(token: &str) -> Self {
        Self(token.to_owned())
    }
}

impl fmt::Debug for SessionId {
    // A session is a credential (bound to one endpoint, but still): keep it
    // out of logs.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SessionId(<redacted>)")
    }
}

/// The most characters the server keeps of each of `Hello`'s strings:
/// `client_name`, `client_version` and `device_name`. It cuts a
/// longer one to this many, and keeps and shows only that.
pub const MAX_HELLO_TEXT: usize = 128;

/// `text` cut to [`MAX_HELLO_TEXT`] characters: what a server keeps of a
/// device's strings (a `Hello`'s, an offered TV's name), and a device of
/// an invite link's name.
pub fn cut(text: &mut String) {
    if let Some((at, _)) = text.char_indices().nth(MAX_HELLO_TEXT) {
        text.truncate(at);
    }
}

/// An invite's code and the account to make with it (`RedeemInvite`).
/// `code` as the link carries it ([`crate::invite::Invite::code`]);
/// any case, dashes or spaces are taken.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedeemInvite {
    pub code: String,
    pub username: String,
    /// What to show for them; the username when `None`.
    #[serde(deserialize_with = "spoolframe_types::required::option")]
    pub display_name: Option<String>,
    pub password: String,
}

impl fmt::Debug for RedeemInvite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedeemInvite")
            .field("code", &"<redacted>")
            .field("username", &self.username)
            .field("display_name", &self.display_name)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// An invite's code and the account to make with it and a passkey
/// (`BeginInvitePasskey`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeginInvitePasskey {
    pub code: String,
    pub username: String,
    /// What to show for them; the username when `None`.
    #[serde(deserialize_with = "spoolframe_types::required::option")]
    pub display_name: Option<String>,
}

impl fmt::Debug for BeginInvitePasskey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BeginInvitePasskey")
            .field("code", &"<redacted>")
            .field("username", &self.username)
            .field("display_name", &self.display_name)
            .finish()
    }
}

/// Which HLS playlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ManifestKind {
    /// The top playlist, naming the variant.
    Multivariant,
    /// The variant's segments.
    Media,
    /// The subtitle rendition's WebVTT segments, read with
    /// `ReadSubtitleSegment`; there when the plan has a subtitle.
    Subtitles,
    #[serde(other)]
    Unknown,
}

/// Rows for a home screen. Every item carries the user's playback state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct HomeScreen {
    /// Started and not finished, most recent first.
    pub continue_watching: Vec<Item>,
    /// For each recently watched show, its next unwatched episode.
    pub next_up: Vec<Item>,
    pub recently_added: Vec<Item>,
    /// Experimental (`federation`): the items of these rows that
    /// are no longer available: their paired server unpaired, or stopped
    /// sharing their library. Shown as such, and not played. Only to a
    /// client that named the feature, as every `fed:` id is; left out when
    /// empty, as experimental fields are.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable: Vec<MediaId>,
    /// Experimental (`federation`): each paired server's own row,
    /// what it shared lately, by the server's name. A row the user turned
    /// off (`SetServerRow`) is listed with no items, for the setting. Left
    /// out when empty, as experimental fields are.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub servers: Vec<ServerRow>,
}

/// A paired server's row on Home.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct ServerRow {
    pub server: spoolframe_types::LibraryServer,
    /// Whether the user shows it (`SetServerRow`); a row not shown has no
    /// items.
    pub shown: bool,
    /// What it shared most recently first, as this server cached it.
    pub items: Vec<Item>,
}

/// An address a device reached the server from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct DeviceAddress {
    /// Its IP address as text: `192.168.86.20`, `fd7a:115c:a1e0::1`. An
    /// IPv4 address is never in its IPv6-mapped form.
    pub address: String,
    /// What kind of network that address is on, as the server judges it.
    pub network: AddressNetwork,
}

/// What kind of network an address is on, as the server's web approval
/// page judges it too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AddressNetwork {
    /// The server's own machine: `127.0.0.0/8`, `::1`.
    Loopback,
    /// A home, office or VPN network: private IPv4 ranges, link-local,
    /// CGNAT and VPNs' `100.64.0.0/10`, IPv6 unique-local and link-local.
    Local,
    /// A public address: a device far from the approver, which is what a
    /// sign-in code sent to someone else (device-code phishing) looks
    /// like. The approval warns.
    Internet,
    /// A kind this build does not know, from a newer server. Show the
    /// address and warn as for [`AddressNetwork::Internet`].
    #[serde(other)]
    Unknown,
}

#[cfg_attr(feature = "uniffi", uniffi::export)]
impl DeviceAddress {
    /// On the server's own machine or its network: the approval says
    /// where it asked from rather than warn.
    pub fn is_local(&self) -> bool {
        matches!(
            self.network,
            AddressNetwork::Loopback | AddressNetwork::Local
        )
    }
}
