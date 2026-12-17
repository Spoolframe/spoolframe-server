//! What the handlers serve from (ARCHITECTURE §11): the shared
//! [`Services`] every part of the server is reached through, and the
//! interfaces of the front ends one handler reaches another through.

use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use spoolframe_catalog::Catalog;
use spoolframe_media::Prober;
use spoolframe_protocol::PlaybackHandle;
use spoolframe_protocol::experimental::HttpPlaybackRefusal;

use crate::artwork::ArtworkCache;
use crate::auth::Auth;
use crate::encode::job::Jobs;
use crate::playback::{Playback, Playbacks};
use crate::subtitles::Subtitles;
use crate::transcode::Transcoding;
use crate::watch::Watch;

/// What the client protocol serves from.
#[derive(Clone)]
pub struct Services {
    pub auth: Auth,
    pub catalog: Arc<dyn Catalog>,
    /// Changes each time the catalog's libraries may have changed
    /// ([`crate::catalog::LiveCatalog::changes`]); `None` for a catalog
    /// that never changes.
    pub catalog_changes: Option<tokio::sync::watch::Receiver<u64>>,
    /// The live catalog `catalog` is, when it is one: what a flush
    /// changes and what Plex's changes are told from (RFC-007). `None`
    /// for a catalog that is not Plex's, which has neither.
    pub live: Option<Arc<crate::catalog::LiveCatalog>>,
    pub prober: Arc<Prober>,
    pub artwork: Arc<ArtworkCache>,
    pub playbacks: Arc<Playbacks>,
    pub watch: Arc<Watch>,
    /// Playlists (PX-40).
    pub playlists: Arc<crate::playlists::Playlists>,
    /// The encoders the planner may use (P2-02).
    pub transcoding: Arc<Transcoding>,
    /// Running encodes (P2-03).
    pub jobs: Arc<Jobs>,
    /// Bitmap subtitles read as text (P2-07).
    pub subtitles: Arc<Subtitles>,
    /// External text subtitles synced and offset (PX-03).
    pub subtitle_timings: Arc<crate::subtitle_sync::SubtitleTimings>,
    /// Subtitles downloaded from OpenSubtitles on demand (PX-02).
    pub subtitle_downloads: Arc<crate::subtitle_downloads::SubtitleDownloads>,
    /// The optimized copies (PX-37), which a playback plays in place of
    /// an encode whenever one fits; `None` plays none. The server always
    /// gives it.
    pub optimized: Option<Arc<crate::optimized::Pool>>,
    /// `optimized.binge_ahead`: an episode's playback has the pool make
    /// the next one ahead.
    pub binge_ahead: bool,
    /// Downloads (PX-38), with the pool they use.
    pub downloads: Arc<crate::downloads::Downloads>,
    /// Frame previews for scrubbing (P3-13).
    pub previews: Arc<crate::previews::Previews>,
    /// Keyframes read ahead of any play (`experimental.index_ahead`).
    pub index_ahead: Arc<crate::index_ahead::IndexAhead>,
    /// Picture subtitles read as text in the background
    /// ([`crate::ocr_ahead`]).
    pub ocr_ahead: Arc<crate::ocr_ahead::OcrAhead>,
    /// The work told what will likely be played next ([`crate::next_up`]):
    /// subtitles read ahead, the next episode's disk woken.
    pub next_up: crate::next_up::NextUpHook,
    /// The next episode's disk woken, as the hook has it: for its counts.
    pub warm_up: Arc<crate::warm_up::WarmUp>,
    /// Subtitles read ahead, as the hook has it: for its counts.
    pub subtitles_ahead: Arc<crate::subtitle_ahead::SubtitlesAhead>,
    /// The apps' passkeys (P3-19).
    pub app_passkeys: Arc<crate::app_passkeys::AppPasskeys>,
    /// The web UI's origin (`admin.public_url`), where a browser approves
    /// a device's sign-in (P3-05); `None` without one.
    pub public_url: Option<String>,
    /// Users' Plex links and their sync (P3-12), for `GetPlexLink`; `None`
    /// on a server that links no Plex accounts.
    pub plex_accounts: Option<Arc<crate::plex_accounts::PlexAccounts>>,
    pub plex_sync: Option<Arc<crate::plex_sync::WatchSync>>,
    /// What the client protocol counts, and where its parts are read
    /// from for the metrics (P3-14).
    pub metrics: Arc<crate::metrics::Metrics>,
    /// The devices connected now and what they play (P3-15).
    pub connected: Arc<crate::connected::Connected>,
    /// What finds the public addresses `network.wan` asks for (P6-02).
    pub wan: crate::wan::Finders,
    /// The WAN uplink budget, the LAN, and the playbacks off it (PX-46).
    pub uplink: Arc<crate::uplink::Uplink>,
    /// The HTTP playback port (PX-49), bound at start; off by default.
    pub http_playback: HttpPlaybackSettings,
    /// Federation (P8-01), while `experimental.federation` is on; `None`
    /// closes `spoolframe/federation/1` at once.
    pub federation: Option<Arc<crate::federation::Federation>>,
    /// Who may see each source (P9-12): every request is served the
    /// catalog without the sources hidden from its person.
    pub sharing: Arc<crate::sharing::Sharing>,
}

impl Services {
    /// What a range read checks its playback against
    /// ([`crate::reads::use_playback_checked`]).
    pub fn checks(&self) -> crate::reads::PlaybackChecks<'_> {
        crate::reads::PlaybackChecks {
            playbacks: &self.playbacks,
            auth: &self.auth,
            catalog: &self.catalog,
            sharing: &self.sharing,
        }
    }
}

impl std::fmt::Debug for Services {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Services").finish_non_exhaustive()
    }
}

/// `http_playback` (PX-49): the HTTP playback port's settings, plain data
/// the port is started from. A token lives as long as an idle playback
/// does ([`crate::playback::IDLE`]) unless the config says otherwise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpPlaybackSettings {
    /// Where the port listens; `None`, the default: off, and nothing
    /// listens.
    pub listen: Option<SocketAddr>,
    /// The host a URL names for a client that reached the server through a
    /// relay or over the Internet (`http_playback.address`); `None`: such a
    /// client gets no URL. A client on the LAN gets the address it reached
    /// the server at, or another of the same interface's that the port
    /// listens on (`host_for`).
    pub address: Option<String>,
    /// How long a token lives with no request.
    pub idle: Duration,
    /// At most this many connections open on the port at once. Not read
    /// from the config: tests lower it.
    pub max_connections: NonZeroUsize,
    /// How long the port waits for a connection's next request head. Not
    /// read from the config: tests shorten it.
    pub header_timeout: Duration,
}

impl Default for HttpPlaybackSettings {
    fn default() -> Self {
        Self {
            listen: None,
            address: None,
            idle: crate::playback::IDLE,
            // A TV or a phone holds a handful.
            max_connections: NonZeroUsize::new(256).expect("not zero"),
            // Longer than a playing player waits between segments; a
            // paused one's connection is closed, and it opens another.
            header_timeout: Duration::from_secs(30),
        }
    }
}

/// The HTTP playback port (PX-49) as a handler sees it: the URL of a
/// playback for a player to fetch, and whether a player still fetches
/// one. The port implements it; client/1 answers `HttpPlaybackUrl` with
/// it, and keeps a playback a player holds when its device goes.
pub trait PlaybackUrls: Send + Sync + std::fmt::Debug {
    /// A URL for `playback` (`handle`'s) that names an address `lan`, the
    /// address a LAN client reached the server at, can reach, of
    /// `interfaces`; or why there is none.
    fn url(
        &self,
        handle: &PlaybackHandle,
        playback: &Playback,
        lan: Option<IpAddr>,
        interfaces: &[crate::announce::Interface],
    ) -> Result<String, HttpPlaybackRefusal>;

    /// Whether a player fetched `handle`'s playback lately.
    fn holds(&self, handle: &str) -> bool;
}
