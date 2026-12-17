//! The contexts a service is called with (RFC-016 §3.2). A protocol
//! handler (client/1 today) builds them from its connection, its handshake
//! and the session it authenticated; nothing here names a connection or an
//! envelope type, so a second handler can build them from its own.

use std::collections::BTreeSet;
use std::net::IpAddr;
use std::sync::Arc;

use iroh::EndpointId;
use spoolframe_protocol::{SeenPath, SessionId};
use spoolframe_types::{ClientCapabilities, LibraryId, Platform};

use crate::principal::{Principal, Who};

/// What the device said of itself when it connected (client/1: `Hello`).
#[derive(Debug, Clone)]
pub struct ClientInfo {
    pub platform: Platform,
    pub device_name: Option<String>,
    pub client_name: String,
    /// BCP 47; picks tracks when the request names none.
    pub language: Option<String>,
}

/// What the handshake agreed, as values: a handler fills it from its own
/// handshake, and services see only the result of its gating.
#[derive(Debug, Clone, Default)]
pub struct Negotiated {
    /// A paired server's items are reachable: the handshake asked for it
    /// and the account is not portable (client/1's `federation_for`).
    pub federated: bool,
    /// The meta libraries (P9-12) are listed and named: the handshake
    /// asked for them.
    pub meta_libraries: bool,
    /// The device's capabilities from the handshake, before any request's
    /// own or the screen's. Shared: the handler holds them for the
    /// connection, and each request's caller points at them.
    pub capabilities: Option<Arc<ClientCapabilities>>,
}

/// Before a session: who asks to sign in, redeem an invite or pair. Built
/// by a handler's arm for those requests alone, when it calls their
/// service, not for every request.
#[derive(Debug, Clone)]
pub struct Stranger {
    /// The device's endpoint.
    pub device: EndpointId,
    /// The device's address, when its path is a known IP path: none
    /// through a relay, which hides it, and while not known.
    pub address: Option<IpAddr>,
    pub client: ClientInfo,
    /// The handshake asked for paired servers and the server has them on
    /// (client/1: the Hello named the experimental feature): a paired
    /// server's play token is redeemed only then. No account is known
    /// yet, so it is not [`Negotiated::federated`].
    pub federated: bool,
}

/// An authenticated request.
#[derive(Debug, Clone)]
pub struct Caller {
    pub who: Who,
    pub session: SessionId,
    /// The device's endpoint: what a playback is owned by, with the session.
    pub device: EndpointId,
    /// The connection the request came on, by an id every handler on the
    /// endpoint shares (client/1: the connection's `stable_id`): not told
    /// its own change, and the key the uplink and the paired servers' plays
    /// know a connection by.
    pub origin: usize,
    /// Its profile is not locked on this connection (P2-08), as the
    /// handler's lock check found it when it let the request in: false
    /// only for the few requests a locked profile may make (who it is,
    /// and unlocking), and for a session a one-time password opened.
    /// The locks themselves are the handler's.
    pub unlocked: bool,
    pub client: ClientInfo,
    pub negotiated: Negotiated,
    /// The libraries hidden from the person asking (P9-12): every catalog
    /// read a service makes for this request is served without them.
    pub hidden: Arc<BTreeSet<LibraryId>>,
}

impl Caller {
    pub fn principal(&self) -> Principal {
        self.who.principal()
    }
}

/// One reading of the device's path, as a request plans, admits and
/// answers with.
#[derive(Debug, Clone)]
pub struct LinkReading {
    pub on_lan: bool,
    /// What the reply's `seen_path` tells the device.
    pub seen: SeenPath,
    /// How the log names the path.
    pub shown: String,
}

impl LinkReading {
    /// A reply's `wan`: whether the path is off the LAN, as the planner
    /// and the per-stream cap take it. Not whether the playback holds a
    /// share: one that started on the LAN and moved off it holds none,
    /// and is planned off the LAN all the same.
    pub fn wan(&self) -> Option<bool> {
        Some(!self.on_lan)
    }
}

/// The connection's link, asked when needed: its answer changes while a
/// start is prepared.
pub trait Link: Send + Sync {
    fn reading(&self) -> LinkReading;
    /// On the LAN and held there: a WAN admission that starts only now is
    /// let go of at once.
    fn lan_held(&self) -> bool;
}

/// Only for playback starts and controls: what a playback is held by.
pub struct Seat<'a> {
    /// The connection's number, never reused: what its playbacks name it
    /// by (client/1: `ConnectionState.number`, not its `stable_id`).
    pub connection: u64,
    pub link: &'a dyn Link,
}
