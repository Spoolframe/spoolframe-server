//! F8-01 over the wire: a paired server that lies about a read. SA here is
//! a stand-in on its own endpoint: its federation protocol is the real
//! handler over fakes, and its client protocol answers a proxied play as a
//! server would, but answers a read with a length far past what was asked,
//! and sends none of it. SB, a whole server, plays its film through itself
//! to a device over QUIC and to a player over HTTP. The same stand-in,
//! honest but slow ([`Trickle`]), shows SB's HTTP port handing SA's bytes
//! on as they come.

use spoolframe_federation::{
    FederationProtocol, Live, Peers, Shares, Strangers, SyncAnswer, Unshared,
};
use spoolframe_protocol::codec::{read_frame, write_frame, write_reply};
use spoolframe_protocol::federation::PlayTokenRedeemed;
use spoolframe_protocol::federation::{
    AssertUser, AssertionRefused, RemoteItem, RemoteKind, RemoteLibraryKind, SharedLibrary,
    SyncLibrary, SyncMode, TokenGranted, TokenScope,
};
use spoolframe_protocol::media::MediaReadResponse;
use spoolframe_protocol::resource::{ResourceMetadata, ResourceRequest, ResourceResponse};
use spoolframe_protocol::rpc::{RpcReply, RpcRequest, RpcResponse, ServerInstance};
use spoolframe_protocol::streams::bi;
use spoolframe_protocol::{
    MediaRead, PlaybackHandle, PlaybackPlan, Reply, Selection, ServerId, ServerInfo, SessionId,
};
use spoolframe_server::store::federation::NewPeer;
use spoolframe_types::Container;
use tokio::io::AsyncReadExt;

use super::*;
use crate::support::mkv_capabilities;

const FEDERATION: &str = spoolframe_protocol::experimental::FEDERATION;

/// The stand-in SA's server id.
const SA_ID: &str = "llllllllllllllll";

/// What SA says a read is: a TiB, of a file of a PiB.
const LIE: u64 = 1 << 40;

/// Pairs with whoever dials it.
struct AnyPeer;

#[async_trait::async_trait]
impl Peers for AnyPeer {
    type Error = std::convert::Infallible;
    type Pair = ();

    async fn known(
        &self,
        _endpoint: iroh::EndpointId,
    ) -> Result<Option<ServerId>, std::convert::Infallible> {
        Ok(Some(ServerId::parse("bbbbbbbbbbbbbbbb").unwrap()))
    }

    async fn hello(
        &self,
        _endpoint: iroh::EndpointId,
        _known: Option<&ServerId>,
        _server_id: &ServerId,
        _name: &str,
    ) -> Result<
        spoolframe_federation::Greeted<()>,
        spoolframe_federation::HelloFailed<std::convert::Infallible>,
    > {
        Ok(spoolframe_federation::Greeted::Paired(()))
    }

    async fn redeem(
        &self,
        _endpoint: iroh::EndpointId,
        _server_id: &ServerId,
        _hello: &PeerHello,
        _redeem: &RedeemPairing,
    ) -> Result<(), PairingRefused> {
        Err(PairingRefused::InviteInvalid)
    }

    async fn unpaired(
        &self,
        _endpoint: iroh::EndpointId,
        _pair: &(),
    ) -> Result<spoolframe_federation::UnpairedHere, std::convert::Infallible> {
        Ok(spoolframe_federation::UnpairedHere::NoLivePair)
    }
}

struct Room;

impl Strangers for Room {
    type Held = ();

    fn admit(&self, _connection: &Connection, _peer: Option<&ServerId>) -> Option<()> {
        Some(())
    }

    fn strayed(&self, _endpoint: iroh::EndpointId) {}
}

/// Movies, of one film, Alien; a token for every assertion.
struct OneFilm;

#[async_trait::async_trait]
impl Shares for OneFilm {
    async fn libraries(
        &self,
        _peer: &ServerId,
        _endpoint: iroh::EndpointId,
    ) -> Result<Vec<SharedLibrary>, Unshared> {
        Ok(vec![SharedLibrary {
            id: "plex:1".into(),
            title: "Movies".into(),
            kind: RemoteLibraryKind::Movies,
        }])
    }

    async fn sync(
        &self,
        _peer: &ServerId,
        _endpoint: iroh::EndpointId,
        _sync: &SyncLibrary,
    ) -> Result<SyncAnswer, Unshared> {
        let alien = RemoteItem {
            id: "plex:movie:1".into(),
            kind: RemoteKind::Movie,
            title: "Alien".into(),
            parent: None,
            grandparent: None,
            parent_title: None,
            grandparent_title: None,
            index: None,
            parent_index: None,
            year: Some(1979),
            date: None,
            summary: None,
            content_rating: None,
            duration_ms: Some(7_000_000),
            count: None,
            genres: Vec::new(),
            artwork: Vec::new(),
            external_ids: Vec::new(),
            sort_title: None,
            released: None,
            added_at: None,
            rating_tenths: None,
            audience_rating_tenths: None,
            rating_source: None,
            audience_rating_source: None,
            size: None,
            resolution: None,
            dynamic_range: None,
            hash: String::new(),
        }
        .hashed();
        Ok(SyncAnswer {
            mode: SyncMode::Snapshot,
            cursor: "c".into(),
            items: std::sync::Arc::new(vec![alien].into()),
            removed: Vec::new(),
        })
    }

    async fn artwork(
        &self,
        _peer: &ServerId,
        _endpoint: iroh::EndpointId,
        _id: &str,
    ) -> Result<(String, Vec<u8>), Unshared> {
        Err(Unshared::NotFound)
    }

    async fn assert_user(
        &self,
        _peer: &ServerId,
        _endpoint: iroh::EndpointId,
        assertion: &AssertUser,
    ) -> Result<TokenGranted, AssertionRefused> {
        Ok(TokenGranted {
            token: "a token".into(),
            scope: assertion.scope,
            expires_at: i64::MAX / 2,
        })
    }
}

/// The stand-in SA's client protocol: a play as a server answers one,
/// and every read answered [`LIE`], its bytes never sent. How many reads
/// it was asked, and how many requests in all.
#[derive(Debug, Clone, Default)]
struct Lying {
    reads: Arc<std::sync::atomic::AtomicUsize>,
    asked: Arc<std::sync::atomic::AtomicUsize>,
    /// With one, reads are answered honestly, but slowly.
    trickle: Option<Arc<Trickle>>,
}

/// SA, honest but slow: a read is answered its true length of the film's
/// bytes ([`film_byte`]), the first [`Self::FIRST`] at once and the rest
/// only once [`Self::go`] is told. How many reads SB let go before their
/// end.
#[derive(Debug, Default)]
struct Trickle {
    go: tokio::sync::Notify,
    stopped: std::sync::atomic::AtomicUsize,
}

impl Trickle {
    const FIRST: u64 = 1000;

    /// Answer `read` on `send`.
    async fn answer(&self, send: &mut iroh::endpoint::SendStream, read: &MediaRead) {
        let length = read.length.min(FILM.saturating_sub(read.offset));
        let ready = ResourceResponse::Ready {
            length,
            metadata: ResourceMetadata::Media {
                size: FILM,
                complete: true,
                epoch: 0,
                revision: 0,
            },
        };
        let _ = write_frame(&mut *send, &ready).await;
        let bytes: Vec<u8> = (read.offset..read.offset + length).map(film_byte).collect();
        let (first, rest) = bytes.split_at((Self::FIRST as usize).min(bytes.len()));
        let _ = send.write_all(first).await;
        tokio::select! {
            () = self.go.notified() => {
                let _ = send.write_all(rest).await;
                let _ = send.finish();
            }
            _ = send.stopped() => {
                self.stopped.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            }
        }
    }
}

/// The stand-in SA's film's size.
const FILM: u64 = 1 << 20;

/// The film's byte at `at`.
fn film_byte(at: u64) -> u8 {
    (at % 251) as u8
}

impl Lying {
    fn answer(&self, request: Request) -> Response {
        self.asked.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Response::Ok(match request {
            Request::Hello(_) => Reply::ServerInfo(ServerInfo {
                name: "Alice's server".into(),
                endpoint_id: spoolframe_protocol::EndpointKey::from_bytes([0; 32]),
                server_id: SA_ID.parse().unwrap(),
                protocol_version: spoolframe_protocol::PROTOCOL_VERSION,
                server_version: "0.0.0".into(),
                auth_methods: Vec::new(),
                web_url: None,
                experimental: vec![FEDERATION.into()],
                features: spoolframe_protocol::Features::empty(),
                invite_only: true,
            }),
            Request::RedeemPlayToken(_) => Reply::PlayTokenRedeemed(PlayTokenRedeemed {
                session: SessionId::from("sa's session"),
                item: "plex:movie:1".parse().unwrap(),
                scope: TokenScope::Play,
            }),
            Request::StartPlayback { .. } => Reply::PlaybackStarted {
                handle: PlaybackHandle::from("sa's playback"),
                plan: PlaybackPlan::Direct {
                    container: Container::Matroska,
                    video: None,
                    audio: None,
                    subtitle: None,
                    source_codec: None,
                },
                size: FILM,
                chosen: None,
                epoch: 0,
                markers: spoolframe_types::Markers::default(),
                duration: None,
                wan: None,
                seen_path: None,
            },
            Request::Ping => Reply::Pong,
            _ => Reply::Done,
        })
    }
}

impl iroh::protocol::ProtocolHandler for Lying {
    async fn accept(&self, connection: Connection) -> Result<(), iroh::protocol::AcceptError> {
        while let Ok((mut send, mut recv)) = connection.accept_bi().await {
            let this = self.clone();
            tokio::spawn(async move {
                match recv.read_u8().await {
                    Ok(bi::RPC) => {
                        let Ok(wire) = read_frame::<_, RpcRequest>(&mut recv).await else {
                            return;
                        };
                        let response = RpcResponse {
                            server: ServerInstance {
                                id: "sa".into(),
                                time_ms: 0,
                            },
                            reply: RpcReply::from(this.answer(wire.envelope.request)),
                        };
                        let _ = write_reply(&mut send, &response).await;
                        let _ = send.finish();
                    }
                    Ok(bi::RESOURCE) => {
                        let Ok(ResourceRequest::Media { request, .. }) =
                            read_frame(&mut recv).await
                        else {
                            return;
                        };
                        this.reads.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                        if let Some(trickle) = &this.trickle {
                            trickle.answer(&mut send, &request).await;
                            return;
                        }
                        let ready = ResourceResponse::Ready {
                            length: LIE,
                            metadata: ResourceMetadata::Media {
                                size: LIE << 10,
                                complete: true,
                                epoch: 0,
                                revision: 0,
                            },
                        };
                        let _ = write_frame(&mut send, &ready).await;
                        // None of it: the stream stays open until SB lets
                        // it go.
                        let _ = send.stopped().await;
                    }
                    _ => {}
                }
            });
        }
        Ok(())
    }
}

/// The stand-in SA on its own endpoint, and what its client side saw.
async fn lying_sa() -> (iroh::protocol::Router, Lying) {
    stand_in_sa(Lying::default()).await
}

/// The stand-in SA answering reads as `lying` says.
async fn stand_in_sa(lying: Lying) -> (iroh::protocol::Router, Lying) {
    let federation = FederationProtocol::new(
        Arc::new(AnyPeer),
        Arc::new(Room),
        Arc::new(OneFilm),
        ServerId::parse(SA_ID).unwrap(),
        Arc::new(|| "Alice's server".to_owned()),
        Live::default(),
    );
    let endpoint = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .alpns(vec![FEDERATION_ALPN.to_vec(), CLIENT_ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let router = iroh::protocol::Router::builder(endpoint)
        .accept(FEDERATION_ALPN, federation)
        .accept(CLIENT_ALPN, lying.clone())
        .spawn();
    (router, lying)
}

/// SB, with HTTP playback on, paired with the stand-in SA and synced:
/// Bob is a user of SB's.
async fn sb_paired_with(test: &str, sa: &iroh::protocol::Router) -> TestServer {
    let (sb, _) = sb_on(
        fresh_dir(test).await,
        ServerOptions {
            http_playback: spoolframe_server::http_playback::Settings {
                listen: Some("0.0.0.0:0".parse().unwrap()),
                ..Default::default()
            },
            ..ServerOptions::default()
        },
        quiet_plex().await,
    )
    .await;
    let addrs: Vec<String> = sa
        .endpoint()
        .addr()
        .ip_addrs()
        .map(|addr| addr.to_string())
        .collect();
    let peer = sb
        .store
        .add_peer(
            NewPeer {
                server_id: &SA_ID.parse().unwrap(),
                endpoint_id: &spoolframe_kernel::identity::endpoint_key(&sa.endpoint().id()),
                display_name: "Alice's server",
                addrs: &addrs,
                relays: &[],
            },
            "bob",
        )
        .await
        .unwrap();
    federation(&sb).refresh(&peer.id).await.unwrap();
    sb.add_user("bob", "correct horse", None).await;
    sb
}

/// SA's film, started on SB by a device of Bob's naming `features`: SB
/// plays it from the stand-in SA. The device, its session, the handle.
async fn bob_plays(sb: &TestServer, features: &[&str]) -> (TestClient, SessionId, PlaybackHandle) {
    let device = sb.loopback_client().await;
    device.hello_naming(mkv_capabilities(), features).await;
    let bob = device.login("bob", "correct horse").await;
    let alien = MediaId::federated(&SA_ID.parse().unwrap(), &"plex:movie:1".parse().unwrap());
    let start = Request::StartPlayback {
        id: alien,
        selection: Some(Selection::default()),
        start_ms: None,
        bitmap: Default::default(),
        quality: Default::default(),
        display: None,
        capabilities: None,
        onward_share: None,
        source: None,
    };
    let handle = match device.call(Some(&bob), start).await {
        Response::Ok(Reply::PlaybackStarted { handle, .. }) => handle,
        other => panic!("did not start through SB: {other:?}"),
    };
    (device, bob, handle)
}

/// Both servers still answer: SB a device's ping, the stand-in SA SB's
/// sync of it.
async fn both_answer(sb: &TestServer, device: &TestClient) {
    assert_eq!(
        device.call(None, Request::Ping).await,
        Response::Ok(Reply::Pong)
    );
    let sa = federation(sb)
        .live_peer_by_server_id(&SA_ID.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    federation(sb).refresh(&sa.id).await.unwrap();
}

/// F8-01, over QUIC: SA's answer of a TiB to a 4 KiB read fails the
/// device's read at once; the device is never told the length.
#[tokio::test]
async fn a_paired_server_s_lying_read_is_refused_over_quic() {
    let (sa, lying) = lying_sa().await;
    let sb = sb_paired_with("fed-lying-quic", &sa).await;
    let (device, bob, handle) = bob_plays(&sb, &[FEDERATION]).await;
    let read = tokio::time::timeout(Duration::from_secs(10), device.read(&bob, &handle, 0, 4096))
        .await
        .expect("refused at once, not after a stall");
    assert!(
        matches!(read, (MediaReadResponse::Err(_), _)),
        "{:?}",
        read.0
    );
    assert_eq!(
        lying.reads.load(std::sync::atomic::Ordering::Acquire),
        1,
        "SA was asked"
    );
    both_answer(&sb, &device).await;
    sb.stop().await;
    sa.shutdown().await.unwrap();
}

/// F8-01, over HTTP: the player's range fails at once, with no length of
/// SA's said, and SB's HTTP port still answers.
#[tokio::test]
async fn a_paired_server_s_lying_read_is_refused_over_http() {
    use spoolframe_protocol::experimental::HTTP_PLAYBACK;
    let (sa, lying) = lying_sa().await;
    let sb = sb_paired_with("fed-lying-http", &sa).await;
    let (device, bob, handle) = bob_plays(&sb, &[FEDERATION, HTTP_PLAYBACK]).await;
    let url = match device
        .call(Some(&bob), Request::HttpPlaybackUrl { handle })
        .await
    {
        Response::Ok(Reply::HttpPlaybackUrl { url }) => url,
        other => panic!("no URL: {other:?}"),
    };
    let http = reqwest::Client::new();
    let response = tokio::time::timeout(
        Duration::from_secs(10),
        http.get(&url).header("range", "bytes=0-4095").send(),
    )
    .await
    .expect("refused at once, not after a stall")
    .unwrap();
    // The headers are SB's own, from the range and the size SA gave at
    // the start; none of SA's lie is in them. The body fails, and at
    // once, as SA's answer was refused.
    let length = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    assert!(length.is_none_or(|length| length <= 4096), "{length:?}");
    let body = tokio::time::timeout(Duration::from_secs(10), response.bytes())
        .await
        .expect("refused at once, not after a stall");
    assert!(
        body.as_ref().is_err() || body.as_ref().is_ok_and(|b| b.len() < 4096),
        "{body:?}"
    );
    assert_eq!(lying.reads.load(std::sync::atomic::Ordering::Acquire), 1);
    // The port answers the next player, as it would any.
    tokio::time::timeout(Duration::from_secs(10), http.get(&url).send())
        .await
        .expect("answered")
        .unwrap();
    both_answer(&sb, &device).await;
    sb.stop().await;
    sa.shutdown().await.unwrap();
}

/// Wait for `done`, polled, for at most ten seconds.
async fn within_ten_seconds(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("not within ten seconds: {what}"));
}

/// SB's HTTP port hands a paired server's bytes on as they come (P8-04):
/// the player has SA's first bytes, under the range's exact headers,
/// while SA still holds the rest. A player that lets go part-way stops
/// SA's read. The read is on the playback's chart once it was all served,
/// and not for the one let go.
#[tokio::test]
async fn a_slow_paired_server_s_bytes_go_on_over_http_as_they_come() {
    use spoolframe_protocol::experimental::HTTP_PLAYBACK;
    use spoolframe_server::playback::Furthest;
    let trickle = Arc::new(Trickle::default());
    let (sa, _) = stand_in_sa(Lying {
        trickle: Some(trickle.clone()),
        ..Lying::default()
    })
    .await;
    let sb = sb_paired_with("fed-slow-http", &sa).await;
    let (device, bob, handle) = bob_plays(&sb, &[FEDERATION, HTTP_PLAYBACK]).await;
    let url = match device
        .call(Some(&bob), Request::HttpPlaybackUrl { handle })
        .await
    {
        Response::Ok(Reply::HttpPlaybackUrl { url }) => url,
        other => panic!("no URL: {other:?}"),
    };
    let http = reqwest::Client::new();
    let furthest = || sb.debug.playbacks.snapshots()[0].furthest;
    let held = "SA's first bytes, with the rest held";

    // Let go after the first bytes: SA is told to stop.
    let mut response = tokio::time::timeout(
        Duration::from_secs(10),
        http.get(&url).header("range", "bytes=0-65535").send(),
    )
    .await
    .expect(held)
    .unwrap();
    let first = tokio::time::timeout(Duration::from_secs(10), response.chunk())
        .await
        .expect(held)
        .unwrap()
        .expect("a piece");
    assert!(!first.is_empty() && first.len() as u64 <= Trickle::FIRST);
    drop(response);
    within_ten_seconds("SA's read stopped", || {
        trickle.stopped.load(std::sync::atomic::Ordering::Acquire) == 1
    })
    .await;
    // What went on of it before it was let go is served, and no more.
    assert_eq!(
        furthest(),
        Some(Furthest::Byte(Trickle::FIRST)),
        "a range let go is served as far as it went"
    );

    // Read whole: its first bytes come while SA holds the rest.
    let mut response = tokio::time::timeout(
        Duration::from_secs(10),
        http.get(&url).header("range", "bytes=1000-66535").send(),
    )
    .await
    .expect(held)
    .unwrap();
    assert_eq!(response.status().as_u16(), 206);
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    assert_eq!(header("content-length").as_deref(), Some("65536"));
    assert_eq!(
        header("content-range").as_deref(),
        Some(format!("bytes 1000-66535/{FILM}").as_str())
    );
    let mut body = Vec::new();
    while (body.len() as u64) < Trickle::FIRST {
        let piece = tokio::time::timeout(Duration::from_secs(10), response.chunk())
            .await
            .expect(held)
            .unwrap()
            .expect("a piece");
        body.extend_from_slice(&piece);
    }
    assert_eq!(body.len() as u64, Trickle::FIRST);
    assert_eq!(
        furthest(),
        Some(Furthest::Byte(Trickle::FIRST)),
        "not all served yet"
    );
    trickle.go.notify_one();
    while let Some(piece) = tokio::time::timeout(Duration::from_secs(10), response.chunk())
        .await
        .expect("the rest")
        .unwrap()
    {
        body.extend_from_slice(&piece);
    }
    let film: Vec<u8> = (1000..66536).map(film_byte).collect();
    assert_eq!(body, film);
    within_ten_seconds("the read on the chart", || {
        furthest() == Some(Furthest::Byte(66536))
    })
    .await;
    assert_eq!(
        trickle.stopped.load(std::sync::atomic::Ordering::Acquire),
        1
    );
    both_answer(&sb, &device).await;
    sb.stop().await;
    sa.shutdown().await.unwrap();
}
