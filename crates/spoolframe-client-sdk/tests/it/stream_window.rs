//! A stream as long as the device's receive window, through a path that
//! loses packets (PX-62, FD-100). The server writes a 16 MiB read, as much
//! as one read may be (`MAX_READ`); the device reads none of it until the
//! server has filled the window, as a player whose buffer is ahead does;
//! and packets of the body are lost on the way. QUIC must hold the whole
//! window and hand it over once the lost packets come again.
//!
//! noq-proto 1.4.0 kept each full-size packet past a gap, or ahead of an
//! unread stretch, as its own buffer and closed the connection with
//! `INTERNAL_ERROR` ("too many gaps in stream buffer") once it held more
//! than 2,048 of them: any window above about 2.4 MiB failed with one lost
//! packet. noq#866, released in noq-proto 1.5.0 (which iroh 1.5 requires),
//! merges contiguous data, as quinn does. What is left is a limit on
//! holes: at most 1,024 spans a stream holds unread at once. Many holes
//! open at once take a loss spread over a whole window in flight, a round
//! trip before the resends fill them.
//!
//! So the lossy paths below lose from half way into the body, when most
//! of the window is in flight, and delay the server's packets 50 ms. By
//! experiment on this path (not kept as tests), a 16 MiB window holds 20 %
//! spread loss at a 50 or 150 ms delay and fails at 25 % (150 ms) or 33 %
//! (50 ms). An 8 MiB window still held at 33 %, too slow to finish in the
//! time a test has, and failed at 50 %. Loss from the start keeps the
//! congestion window, and so the holes, small: with no delay, a 16 MiB
//! window held even every other packet lost.
//!
//! In-process a lost packet comes again within a millisecond, so the loss
//! alone cannot pile a window's worth behind it as a 300 ms path did: the
//! unread stretch and the delay stand in for the round trip.

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use iroh::endpoint::{QuicTransportConfig, VarInt, presets};
use iroh::{Endpoint, EndpointAddr, RelayMode};
use spoolframe_client_sdk::{CONNECTION_WINDOW, STREAM_WINDOW};
use tokio::net::UdpSocket;

const ALPN: &[u8] = b"spoolframe-test/stream-window/1";
/// As much as one read may send (`spoolframe_protocol::media::MAX_READ`).
const BODY: usize = 16 << 20;
/// Datagrams this long or longer carry the body: QUIC's smallest packet.
/// Acknowledgements and iroh's own messages are far shorter.
const FULL_SIZE: usize = 1200;
/// The first full-size packet from the server that may be lost once the
/// body is being written. Not the first: just after the handshake the
/// server may still be probing the path's MTU, and that probe is not the
/// body.
const LOST: u64 = 64;

/// Which full-size packets from the server the path drops, counted from
/// when the body is being written. Resent packets are counted too, so a
/// spread loss loses its share of resends as well, as a bad link does.
#[derive(Debug, Clone, Copy)]
enum Loss {
    /// The [`LOST`]th, once.
    One,
    /// Every `n`th from the `from`th on: 1/`n` of them.
    Every { from: u64, n: u64 },
    /// `k` in a row from the `from`th on, once.
    Burst { from: u64, k: u64 },
}

impl Loss {
    /// Whether the `seen`th full-size packet (from 1) is dropped.
    fn drops(self, seen: u64) -> bool {
        match self {
            Loss::One => seen == LOST,
            Loss::Every { from, n } => seen >= from && (seen - from).is_multiple_of(n),
            Loss::Burst { from, k } => (from..from + k).contains(&seen),
        }
    }
}
/// Where the lossy paths start to lose packets: half way into the body.
/// By then the server has most of the window in flight, so each loss is
/// a hole in what the device holds unread, and holes pile up. A loss
/// from the start keeps the congestion window, and so the holes, small:
/// at no delay even every other packet lost passes.
const LATE: u64 = 6_000;
/// How late the server's packets reach the device on the lossy paths: a
/// resend comes a round trip later, so its hole stays open meanwhile.
const PATH_DELAY: Duration = Duration::from_millis(50);
/// No test takes this long unless something hangs.
const HANG: Duration = Duration::from_secs(120);

async fn within<T>(test: impl Future<Output = T>) -> T {
    tokio::time::timeout(HANG, test)
        .await
        .expect("the test hung")
}

/// The path between the device and the server, and what it did.
struct LossyPath {
    /// Where the device dials the server.
    addr: SocketAddr,
    /// Set once the server writes the body: from then on the `LOST`th
    /// full-size datagram from the server is dropped.
    armed: Arc<AtomicBool>,
    /// Datagrams dropped.
    dropped: Arc<AtomicU64>,
    task: tokio::task::JoinHandle<()>,
}

/// A UDP forwarder to `server`. The device is on IPv4 loopback and the
/// server on IPv6 loopback, each with that one socket, so the addresses
/// iroh learns of the other go nowhere and every packet passes here.
async fn lossy_path(server: SocketAddr, loss: Loss, delay: Duration) -> LossyPath {
    let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr = front.local_addr().unwrap();
    let armed = Arc::new(AtomicBool::new(false));
    let dropped = Arc::new(AtomicU64::new(0));
    let task = tokio::spawn({
        let (armed, dropped) = (armed.clone(), dropped.clone());
        async move {
            // One socket towards the server for each device socket, so that
            // its answers go back to where the packet came from.
            let mut backs: HashMap<SocketAddr, Arc<UdpSocket>> = HashMap::new();
            let seen = Arc::new(AtomicU64::new(0));
            let mut buf = vec![0u8; 65_536];
            while let Ok((n, from)) = front.recv_from(&mut buf).await {
                let back = match backs.get(&from) {
                    Some(back) => back.clone(),
                    None => {
                        let back = Arc::new(UdpSocket::bind("[::1]:0").await.unwrap());
                        let (answers, front) = (back.clone(), front.clone());
                        let (armed, seen, dropped) = (armed.clone(), seen.clone(), dropped.clone());
                        // Each answer goes on `delay` after it came, in order.
                        let (later, mut due) = tokio::sync::mpsc::unbounded_channel::<(
                            tokio::time::Instant,
                            Vec<u8>,
                        )>();
                        tokio::spawn({
                            let front = front.clone();
                            async move {
                                while let Some((at, datagram)) = due.recv().await {
                                    tokio::time::sleep_until(at).await;
                                    let _ = front.send_to(&datagram, from).await;
                                }
                            }
                        });
                        tokio::spawn(async move {
                            let mut buf = vec![0u8; 65_536];
                            while let Ok((n, _)) = answers.recv_from(&mut buf).await {
                                if n >= FULL_SIZE
                                    && armed.load(Ordering::SeqCst)
                                    && loss.drops(seen.fetch_add(1, Ordering::SeqCst) + 1)
                                {
                                    dropped.fetch_add(1, Ordering::SeqCst);
                                    continue;
                                }
                                if delay.is_zero() {
                                    let _ = front.send_to(&buf[..n], from).await;
                                } else {
                                    let at = tokio::time::Instant::now() + delay;
                                    let _ = later.send((at, buf[..n].to_vec()));
                                }
                            }
                        });
                        backs.insert(from, back.clone());
                        back
                    }
                };
                let _ = back.send_to(&buf[..n], server).await;
            }
        }
    });
    LossyPath {
        addr,
        armed,
        dropped,
        task,
    }
}

/// A server on IPv6 loopback only, answering `ALPN` with its default
/// transport: the body goes out as the server's does.
async fn server() -> Endpoint {
    Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .alpns(vec![ALPN.to_vec()])
        .clear_ip_transports()
        .bind_addr("[::1]:0".parse::<SocketAddr>().unwrap())
        .unwrap()
        .bind()
        .await
        .unwrap()
}

/// A device on IPv4 loopback only, taking `window` bytes of a stream
/// before it reads, as the SDK's endpoint takes `STREAM_WINDOW`, and
/// `CONNECTION_WINDOW` of all of them, as the SDK's does.
async fn device(window: u32) -> Endpoint {
    Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr("127.0.0.1:0".parse::<SocketAddr>().unwrap())
        .unwrap()
        .transport_config(
            QuicTransportConfig::builder()
                .stream_receive_window(VarInt::from_u32(window))
                .receive_window(VarInt::from_u32(CONNECTION_WINDOW))
                .build(),
        )
        .bind()
        .await
        .unwrap()
}

/// A 16 MiB body read whole by a device with `window` bytes of receive
/// window, which reads nothing until the window is full, over a path that
/// loses packets of it as `loss` says.
async fn a_window_fills_past_lost_packets(window: u32, loss: Loss, delay: Duration) {
    let server = server().await;
    let path = lossy_path(server.bound_sockets()[0], loss, delay).await;
    let body: Arc<Vec<u8>> = Arc::new((0..BODY).map(|i| (i % 251) as u8).collect());

    let serving = tokio::spawn({
        let (server, body, armed) = (server.clone(), body.clone(), path.armed.clone());
        async move {
            let conn = server
                .accept()
                .await
                .expect("the device dials")
                .await
                .unwrap();
            let (mut send, mut recv) = conn.accept_bi().await.unwrap();
            let mut request = [0u8; 1];
            recv.read_exact(&mut request).await.unwrap();
            armed.store(true, Ordering::SeqCst);
            let written = send.write_all(&body).await;
            if written.is_ok() {
                send.finish().unwrap();
                // Until the device has read it all, or lost the connection.
                let _ = send.stopped().await;
            }
            (written, conn.stats())
        }
    });

    let device = device(window).await;
    let conn = device
        .connect(EndpointAddr::new(server.id()).with_ip_addr(path.addr), ALPN)
        .await
        .unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send.write_all(&[1]).await.unwrap();

    // Nothing is read until the server has filled the window: what came
    // in is held, every packet of it. The unpatched release closes the
    // connection on the way, which ends the wait as well.
    let deadline = tokio::time::Instant::now() + HANG;
    loop {
        let received = conn.stats().udp_rx.bytes;
        if received >= u64::from(window) || conn.close_reason().is_some() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{received} bytes arrived of the window's {window}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let held = conn.stats().udp_rx.bytes;

    // As `BodyStream::next` reads: 64 KiB at a time.
    let mut got = Vec::with_capacity(BODY);
    let mut buf = vec![0u8; 64 << 10];
    loop {
        match recv.read(&mut buf).await {
            Ok(Some(n)) => got.extend_from_slice(&buf[..n]),
            Ok(None) => break,
            Err(e) => panic!(
                "the read failed after {} bytes, {held} bytes having arrived unread: {e:?}; \
                 the connection closed: {:?}",
                got.len(),
                conn.close_reason()
            ),
        }
    }
    assert_eq!(got.len(), BODY);
    assert!(got == *body, "the body read back differs");

    let (written, server_stats) = serving.await.unwrap();
    assert!(written.is_ok(), "{written:?}");
    let dropped = path.dropped.load(Ordering::SeqCst);
    match loss {
        Loss::One => assert_eq!(dropped, 1, "one packet is lost"),
        Loss::Burst { k, .. } => assert_eq!(dropped, k, "{k} packets in a row are lost"),
        // A 16 MiB body is about 11,500 full-size packets.
        Loss::Every { from, n } => assert!(
            dropped >= 11_000u64.saturating_sub(from) / n,
            "{dropped} lost at 1/{n} from {from}"
        ),
    }
    assert!(
        server_stats.lost_packets >= 1,
        "the server saw no loss: {server_stats:?}"
    );

    conn.close(VarInt::from_u32(0), b"done");
    device.close().await;
    server.close().await;
    path.task.abort();
}

/// The window the SDK's endpoint takes.
#[tokio::test(flavor = "multi_thread")]
async fn the_sdks_window_fills_past_a_lost_packet() {
    within(a_window_fills_past_lost_packets(
        STREAM_WINDOW,
        Loss::One,
        Duration::ZERO,
    ))
    .await;
}

/// The window the SDK took until 0.14.4, which the unpatched release
/// cannot hold: about 5,800 packets of it, of 2,048 allowed.
#[tokio::test(flavor = "multi_thread")]
async fn an_8_mib_window_fills_past_a_lost_packet() {
    within(a_window_fills_past_lost_packets(
        8 << 20,
        Loss::One,
        Duration::ZERO,
    ))
    .await;
}

/// A bad Wi-Fi or relay path: one packet in 50 lost, resends too.
#[tokio::test(flavor = "multi_thread")]
async fn the_sdks_window_fills_past_2_percent_loss() {
    within(a_window_fills_past_lost_packets(
        STREAM_WINDOW,
        Loss::Every { from: LATE, n: 50 },
        PATH_DELAY,
    ))
    .await;
}

/// A path that drops out for a moment: 100 packets in a row lost.
#[tokio::test(flavor = "multi_thread")]
async fn the_sdks_window_fills_past_a_burst_of_100_lost_packets() {
    within(a_window_fills_past_lost_packets(
        STREAM_WINDOW,
        Loss::Burst { from: LATE, k: 100 },
        PATH_DELAY,
    ))
    .await;
}

/// A harsh path: one packet in 20 lost, resends too.
#[tokio::test(flavor = "multi_thread")]
async fn the_sdks_window_fills_past_5_percent_loss() {
    within(a_window_fills_past_lost_packets(
        STREAM_WINDOW,
        Loss::Every { from: LATE, n: 20 },
        PATH_DELAY,
    ))
    .await;
}

/// Streams more than the connection's window holds, none of them read:
/// the server sends no more than the connection's window in all, and the
/// rest waits on it.
#[tokio::test(flavor = "multi_thread")]
async fn unread_streams_together_hold_no_more_than_the_connection_s_window() {
    const STREAMS: usize = 5;
    let server = server().await;
    // A path that loses nothing: the device dials the server through it.
    let path = lossy_path(
        server.bound_sockets()[0],
        Loss::Burst { from: 1, k: 0 },
        Duration::ZERO,
    )
    .await;
    let addr = path.addr;
    let body: Arc<Vec<u8>> = Arc::new(vec![7u8; STREAM_WINDOW as usize]);
    let serving = tokio::spawn({
        let (server, body) = (server.clone(), body.clone());
        async move {
            let conn = server
                .accept()
                .await
                .expect("the device dials")
                .await
                .unwrap();
            for _ in 0..STREAMS {
                let (mut send, mut recv) = conn.accept_bi().await.unwrap();
                let mut request = [0u8; 1];
                recv.read_exact(&mut request).await.unwrap();
                let body = body.clone();
                tokio::spawn(async move {
                    let _ = send.write_all(&body).await;
                });
            }
            conn
        }
    });
    let device = device(STREAM_WINDOW).await;
    let conn = device
        .connect(EndpointAddr::new(server.id()).with_ip_addr(addr), ALPN)
        .await
        .unwrap();
    let mut streams = Vec::new();
    for _ in 0..STREAMS {
        let (mut send, recv) = conn.open_bi().await.unwrap();
        send.write_all(&[1]).await.unwrap();
        streams.push((send, recv));
    }
    // Until nothing more arrives for a while.
    let deadline = tokio::time::Instant::now() + HANG;
    let mut last = 0;
    let mut still = 0;
    while still < 10 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let received = conn.stats().udp_rx.bytes;
        if received == last {
            still += 1;
        } else {
            (last, still) = (received, 0);
        }
    }
    // Packet headers and acknowledgements add a little to the payload.
    let most = u64::from(CONNECTION_WINDOW) + u64::from(CONNECTION_WINDOW) / 10;
    assert!(last <= most, "{last} bytes arrived unread, past {most}");
    assert!(
        last >= u64::from(CONNECTION_WINDOW),
        "{last} bytes arrived: each stream is still sent its window up to the connection's"
    );
    drop(streams);
    let server_conn = serving.await.unwrap();
    server_conn.close(VarInt::from_u32(0), b"done");
    conn.close(VarInt::from_u32(0), b"done");
    device.close().await;
    server.close().await;
    path.task.abort();
}
