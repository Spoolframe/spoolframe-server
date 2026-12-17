//! The dialling server's side of `spoolframe/federation/1`: redeeming
//! another server's pairing invite, telling a paired server it is
//! unpaired, and replicating what a paired server shares (P8-02).

use std::time::Duration;

use iroh::endpoint::{Connection, RecvStream, VarInt};
use iroh::{Endpoint, EndpointAddr};
use spoolframe_protocol::FEDERATION_ALPN;
use spoolframe_protocol::codec::{MAX_FRAME, read_frame_within, read_reply_within, write_frame};
use spoolframe_protocol::federation::{
    ArtworkFetch, AssertUser, AssertionRefused, MAX_ARTWORK_BYTES, MAX_ARTWORK_REPLY, MAX_REQUEST,
    Paired, PairingRefused, PeerHello, PeerInfo, PeerReply, PeerRequest, RedeemPairing,
    SharedLibrary, SubtitleDownloadAsk, SubtitleRemovalAsk, SubtitleSearchAsk, SyncLibrary,
    SyncMode, SyncPage, TokenGranted, Unpaired, libraries_within_bounds,
};
use spoolframe_types::{SubtitleDownloaded, SubtitleSearch};

/// How long a request may take, from opening its stream to its whole
/// reply: a peer that grants no stream, or no credit to write the request
/// with, is given up on as one that never replies (C8-05).
pub(crate) const REPLY_WAIT: Duration = Duration::from_secs(15);

/// How long dialling another server and its `Hello` may take together:
/// the dial's own wait, and a reply's.
pub(crate) const CONNECT_WAIT: Duration = Duration::from_secs(30);

/// How long a sync's first page may take: the other server walks the
/// whole library before it answers. The dialled side gives its work the
/// same (X8-02): what the asker has given up on is not worth finishing.
pub(crate) const FIRST_PAGE_WAIT: Duration = Duration::from_secs(600);

/// How long each page after the first may take. The dialled side gives
/// each page's sending the same, less its margin (Y8-04).
pub(crate) const PAGE_WAIT: Duration = Duration::from_secs(60);

/// How long one pair's sync may take, every library and page together
/// (C8-05): each page comes within its own wait, but 2,000 of them, each
/// just inside it, would hold the pair's place for more than a day. The
/// dialled side gives a sync's whole answer the same (Y8-04): what the
/// asker has given up on is not worth sending.
pub const SYNC_WAIT: Duration = Duration::from_secs(30 * 60);

/// How long an image may take, from its request to the whole of it.
pub(crate) const ARTWORK_WAIT: Duration = Duration::from_secs(60);

/// How long a subtitle ask may take (P8-07): the other server asks a
/// subtitle site, as long as the client protocol lets a device wait.
pub(crate) const SUBTITLE_WAIT: Duration =
    Duration::from_secs(spoolframe_protocol::policy::wait::SUBTITLE_SITE.as_secs() + 15);

/// Why talking to another server did not go as asked.
#[derive(Debug, thiserror::Error)]
pub enum DialError {
    /// It could not be reached.
    #[error("cannot reach the server: {0}")]
    Unreachable(String),
    /// The connection or a stream broke, or a reply did not come in time
    /// or did not read.
    #[error("the server stopped answering: {0}")]
    Broken(String),
    /// It refused.
    #[error("the server refused: {0}")]
    Refused(PairingRefused),
    /// It answered with something that is not an answer to what was
    /// asked.
    #[error("the server answered out of turn")]
    OutOfTurn,
    /// What was asked of it is not shared with this server (any more).
    #[error("the server does not share that with this one")]
    NotShared,
    /// Shared, but not there now.
    #[error("the server has no such thing now")]
    NotFound,
    /// It cannot answer now.
    #[error("the server cannot answer now")]
    Unavailable,
    /// It minted no token for an assertion (P8-03).
    #[error("the server refused the assertion: {0}")]
    NotGranted(AssertionRefused),
    /// It refused a subtitle ask as the client protocol refuses one
    /// (P8-07): what the device is told.
    #[error("the server refused: {0:?}")]
    Failed(spoolframe_protocol::Error),
    /// This server got no random bytes from the OS for what it sends:
    /// nothing was sent.
    #[error("no random bytes for the request")]
    NoRandomness(#[source] getrandom::Error),
}

/// The pages of a sync's answer, read one at a time from its stream.
#[derive(Debug)]
pub struct Pages {
    recv: RecvStream,
    /// The first page's mode and cursor: every page must say the same.
    first: Option<(SyncMode, String)>,
    done: bool,
}

impl Pages {
    /// The next page, cut to the bounds; `None` once the last was read.
    pub async fn next(&mut self) -> Result<Option<SyncPage>, DialError> {
        if self.done {
            return Ok(None);
        }
        let wait = if self.first.is_none() {
            FIRST_PAGE_WAIT
        } else {
            PAGE_WAIT
        };
        let reply = tokio::time::timeout(wait, read_frame_within(&mut self.recv, MAX_FRAME))
            .await
            .map_err(|_| DialError::Broken("no page in time".into()))?
            .map_err(|e| DialError::Broken(e.to_string()))?;
        let page = match reply {
            PeerReply::Page(page) => page.within_bounds(),
            PeerReply::NotShared if self.first.is_none() => return Err(DialError::NotShared),
            PeerReply::Unavailable if self.first.is_none() => return Err(DialError::Unavailable),
            _ => return Err(DialError::OutOfTurn),
        };
        let said = (page.mode, page.cursor.clone());
        match &self.first {
            None => self.first = Some(said),
            Some(first) if *first != said => return Err(DialError::OutOfTurn),
            Some(_) => {}
        }
        self.done = !page.more;
        Ok(Some(page))
    }
}

/// A connection to another server, its `Hello` answered.
#[derive(Debug)]
pub struct Dialed {
    connection: Connection,
}

impl Dialed {
    /// Dial `addr` from `endpoint` (the server's own: its key is who it
    /// is to the other) and say `hello`: the connection and what the
    /// other said of itself and of this server.
    pub async fn connect(
        endpoint: &Endpoint,
        addr: EndpointAddr,
        hello: PeerHello,
    ) -> Result<(Self, PeerInfo), DialError> {
        let connected = async {
            let connection = crate::dial(endpoint, addr, FEDERATION_ALPN).await?;
            Self::hello_on(connection, hello).await
        };
        // One that takes the connection and never lets Hello through holds
        // no dial for ever (C8-05).
        tokio::time::timeout(CONNECT_WAIT, connected)
            .await
            .map_err(|_| DialError::Unreachable("no answer in time".into()))?
    }

    /// Say `hello` on `connection`, just made: the connection and what the
    /// other said of itself and of this server.
    pub(crate) async fn hello_on(
        connection: Connection,
        hello: PeerHello,
    ) -> Result<(Self, PeerInfo), DialError> {
        let dialed = Self { connection };
        match dialed.ask(&PeerRequest::Hello(hello)).await? {
            PeerReply::Info(info) => Ok((dialed, info)),
            PeerReply::Refused { reason } => {
                dialed.close();
                Err(DialError::Refused(reason))
            }
            // It cannot say what this server is to it now: nothing is
            // concluded of the pair, and it is dialled again later.
            PeerReply::Unavailable => {
                dialed.close();
                Err(DialError::Unavailable)
            }
            _ => {
                dialed.close();
                Err(DialError::OutOfTurn)
            }
        }
    }

    /// Redeem the other server's pairing invite.
    pub async fn redeem(&self, redeem: RedeemPairing) -> Result<Paired, DialError> {
        match self.ask(&PeerRequest::RedeemPairing(redeem)).await? {
            PeerReply::Paired(paired) => Ok(paired),
            PeerReply::Refused { reason } => Err(DialError::Refused(reason)),
            // It could not pair in time: whether it did shows at the next
            // hello, and redeeming the same invite again finishes it.
            PeerReply::Unavailable => Err(DialError::Unavailable),
            _ => Err(DialError::OutOfTurn),
        }
    }

    /// Tell the other server this one unpaired.
    pub async fn unpaired(&self) -> Result<(), DialError> {
        match self.ask(&PeerRequest::Unpaired(Unpaired {})).await? {
            PeerReply::Done => Ok(()),
            PeerReply::Refused { reason } => Err(DialError::Refused(reason)),
            // It could not revoke its side: not done.
            PeerReply::Unavailable => Err(DialError::Unavailable),
            _ => Err(DialError::OutOfTurn),
        }
    }

    /// Tell the other server what this one shares with it changed: it
    /// syncs this one soon. One that does not know the notice resets its
    /// stream, an error here the sender can let go.
    pub async fn shares_changed(&self) -> Result<(), DialError> {
        match self.ask(&PeerRequest::SharesChanged).await? {
            PeerReply::Done => Ok(()),
            _ => Err(DialError::OutOfTurn),
        }
    }

    /// The libraries the other server shares with this one now (P8-02),
    /// cut to the bounds.
    pub async fn libraries(&self) -> Result<Vec<SharedLibrary>, DialError> {
        Ok(self.libraries_named().await?.0)
    }

    /// [`Dialed::libraries`], and what the other server calls itself now,
    /// if it said: one before 0.16.3 does not.
    pub async fn libraries_named(&self) -> Result<(Vec<SharedLibrary>, Option<String>), DialError> {
        match self.ask_within(&PeerRequest::Libraries, MAX_FRAME).await? {
            PeerReply::Libraries { libraries, name } => {
                Ok((libraries_within_bounds(libraries), name))
            }
            PeerReply::Unavailable => Err(DialError::Unavailable),
            _ => Err(DialError::OutOfTurn),
        }
    }

    /// Ask for a shared library's changes (P8-02): the pages of the
    /// answer, to read in turn. Nothing of it is to be kept until the last
    /// page is read.
    pub async fn sync(&self, sync: SyncLibrary) -> Result<Pages, DialError> {
        let recv = within(
            REPLY_WAIT,
            "no stream in time",
            self.send(&PeerRequest::Sync(sync)),
        )
        .await?;
        Ok(Pages {
            recv,
            first: None,
            done: false,
        })
    }

    /// Image `id` of an item the other server shares with this one
    /// (P8-02): its media type and bytes.
    pub async fn artwork(&self, id: &str) -> Result<(String, Vec<u8>), DialError> {
        let fetch = PeerRequest::Artwork(ArtworkFetch { id: id.to_owned() });
        let reply = within(ARTWORK_WAIT, "no image in time", async {
            let mut recv = self.send(&fetch).await?;
            read_reply_within(&mut recv, MAX_ARTWORK_REPLY)
                .await
                .map_err(|e| DialError::Broken(e.to_string()))
        })
        .await?;
        match reply {
            PeerReply::Artwork {
                content_type,
                bytes,
            } if bytes.len() <= MAX_ARTWORK_BYTES => Ok((content_type, bytes)),
            PeerReply::NotShared => Err(DialError::NotShared),
            PeerReply::NotFound => Err(DialError::NotFound),
            PeerReply::Unavailable => Err(DialError::Unavailable),
            _ => Err(DialError::OutOfTurn),
        }
    }

    /// Vouch for one of this server's users to the other, which shares
    /// the item they want (P8-03): its token.
    pub async fn assert_user(&self, assertion: AssertUser) -> Result<TokenGranted, DialError> {
        match self
            .ask_within(&PeerRequest::AssertUser(assertion), MAX_FRAME)
            .await?
        {
            PeerReply::Token(granted) => Ok(granted),
            PeerReply::AssertionRefused { reason } => Err(DialError::NotGranted(reason)),
            _ => Err(DialError::OutOfTurn),
        }
    }

    /// One of this server's users searches subtitles for the other's item
    /// (P8-07).
    pub async fn search_subtitles(
        &self,
        ask: SubtitleSearchAsk,
    ) -> Result<SubtitleSearch, DialError> {
        match self
            .ask_subtitles(&PeerRequest::SearchSubtitles(ask))
            .await?
        {
            PeerReply::SubtitleResults { search } => Ok(search),
            PeerReply::Failed { error } => Err(DialError::Failed(error)),
            _ => Err(DialError::OutOfTurn),
        }
    }

    /// One of this server's users downloads a subtitle result of the
    /// other's item (P8-07), counted under this server there.
    pub async fn download_subtitle(
        &self,
        ask: SubtitleDownloadAsk,
    ) -> Result<SubtitleDownloaded, DialError> {
        match self
            .ask_subtitles(&PeerRequest::DownloadSubtitle(ask))
            .await?
        {
            PeerReply::SubtitleDownloaded { downloaded } => Ok(downloaded),
            PeerReply::Failed { error } => Err(DialError::Failed(error)),
            _ => Err(DialError::OutOfTurn),
        }
    }

    /// One of this server's users removes a downloaded subtitle of the
    /// other's item (P8-07).
    pub async fn remove_subtitle_download(&self, ask: SubtitleRemovalAsk) -> Result<(), DialError> {
        match self
            .ask_subtitles(&PeerRequest::RemoveSubtitleDownload(ask))
            .await?
        {
            PeerReply::Done => Ok(()),
            PeerReply::Failed { error } => Err(DialError::Failed(error)),
            _ => Err(DialError::OutOfTurn),
        }
    }

    /// A subtitle ask and its reply, a whole frame at most, within
    /// [`SUBTITLE_WAIT`].
    async fn ask_subtitles(&self, request: &PeerRequest) -> Result<PeerReply, DialError> {
        within(
            SUBTITLE_WAIT,
            "no reply in time",
            self.exchange(request, MAX_FRAME),
        )
        .await
    }

    /// The connection, to wait for its close.
    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    /// A connection that has said nothing yet.
    #[cfg(test)]
    pub(crate) fn for_tests(connection: Connection) -> Self {
        Self { connection }
    }

    /// Done with it.
    pub fn close(self) {
        self.connection.close(VarInt::from_u32(0), b"done");
    }

    /// `request` on a stream of its own, and its reply: at most
    /// [`MAX_REQUEST`], as a hello, a redemption or an unpairing answers,
    /// the more so from a server not paired yet.
    pub(crate) async fn ask(&self, request: &PeerRequest) -> Result<PeerReply, DialError> {
        self.ask_within(request, MAX_REQUEST).await
    }

    /// [`Dialed::ask`], its reply at most `bound`: a whole frame for the
    /// answers that list (`Libraries`).
    async fn ask_within(&self, request: &PeerRequest, bound: u32) -> Result<PeerReply, DialError> {
        within(
            REPLY_WAIT,
            "no reply in time",
            self.exchange(request, bound),
        )
        .await
    }

    /// `request` on a stream of its own, and its reply, at most `bound`:
    /// with no wait of its own, for the caller's to cover all of it.
    async fn exchange(&self, request: &PeerRequest, bound: u32) -> Result<PeerReply, DialError> {
        let mut recv = self.send(request).await?;
        read_frame_within(&mut recv, bound)
            .await
            .map_err(|e| DialError::Broken(e.to_string()))
    }

    /// `request` on a stream of its own: where its reply comes.
    async fn send(&self, request: &PeerRequest) -> Result<RecvStream, DialError> {
        let broken = |e: String| DialError::Broken(e);
        let (mut send, recv) = self
            .connection
            .open_bi()
            .await
            .map_err(|e| broken(e.to_string()))?;
        write_frame(&mut send, request)
            .await
            .map_err(|e| broken(e.to_string()))?;
        send.finish().map_err(|e| broken(e.to_string()))?;
        Ok(recv)
    }
}

/// `exchange`, given up on as `Broken` (`why`) once `wait` is out.
pub(crate) async fn within<T>(
    wait: Duration,
    why: &str,
    exchange: impl std::future::Future<Output = Result<T, DialError>>,
) -> Result<T, DialError> {
    tokio::time::timeout(wait, exchange)
        .await
        .map_err(|_| DialError::Broken(why.into()))?
}
