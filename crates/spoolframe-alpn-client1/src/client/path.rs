//! The path a connection's packets go by (PX-46): how it is read, followed
//! and logged, the LAN hold, and the LAN address a play is reached at.

use super::*;

/// The most paths a connection's log line names: the first few, which
/// tell how it came to be direct, and the rest left out.
pub(super) const LOGGED_PATHS: usize = 8;

/// The path a connection goes by, as this server judges it (PX-46). The
/// log names it ([`Path`]'s `Display`): `relay` and its URL; or `direct`
/// and the address, `lan` for one on the LAN (in one of this host's
/// subnets, a global IPv6 address in the home's /64 too, private, or in
/// `network.lan_prefixes`, and not in `network.wan_prefixes`). Whether a
/// direct path is a hole punched in NAT or an open port, iroh does not
/// say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LinkPath {
    /// Not known: no path open, or several and none selected. `none` in
    /// the log.
    Unknown,
    /// The path iroh selected, or the only one open, on the LAN.
    Lan(std::net::SocketAddr),
    /// Several open, none selected, and this one of them on the LAN: not
    /// known, and planned off the LAN as [`LinkPath::Unknown`] is. With
    /// none selected iroh marks every path a backup, and noq may send on
    /// any, the relay too: a LAN plan then could go out through the
    /// relay, uncounted. iroh leaves none selected on a connection while
    /// an older one of the same device lingers (#4), which the server
    /// closes as the newer one says `Hello` ([`close::REPLACED`]); iroh
    /// then selects one, and a LAN one is acted on ([`LanHold`]). Named
    /// `lan … (open)` in the log, and told in `seen_path` as not known
    /// with its address, so a live check can tell it from no path at all.
    LanOpen(std::net::SocketAddr),
    /// The path selected, or the only one open, off the LAN.
    Direct(std::net::SocketAddr),
    /// Through a relay, which hides the device's address.
    Relay(iroh::RelayUrl),
    /// A transport this build does not name, as iroh shows it.
    Other(String),
}

impl LinkPath {
    /// Whether `addr` is the open path this one names: the address of
    /// [`LinkPath::Lan`], [`LinkPath::Direct`] or [`LinkPath::Relay`].
    pub(super) fn is(&self, addr: &iroh::TransportAddr) -> bool {
        match (self, addr) {
            (Self::Lan(a) | Self::Direct(a), iroh::TransportAddr::Ip(ip)) => a == ip,
            (Self::Relay(a), iroh::TransportAddr::Relay(url)) => a == url,
            _ => false,
        }
    }

    /// `addr`, a path iroh selected or the only one open.
    fn of(addr: &iroh::TransportAddr, uplink: &crate::uplink::Uplink) -> Self {
        match addr {
            iroh::TransportAddr::Relay(url) => Self::Relay(url.clone()),
            iroh::TransportAddr::Ip(ip) if uplink.is_lan(ip.ip()) => Self::Lan(*ip),
            iroh::TransportAddr::Ip(ip) => Self::Direct(*ip),
            other => Self::Other(format!("{other:?}")),
        }
    }

    /// Whether it is on the LAN (PX-46): selected there, or the only path
    /// open. [`LinkPath::LanOpen`] is not: which path carries the bytes is
    /// not known.
    pub(super) fn on_lan(&self) -> bool {
        matches!(self, Self::Lan(_))
    }

    /// Its kind, for the metrics and the link lines, as [`LinkPath::on_lan`]
    /// takes it.
    pub(super) fn kind(&self) -> crate::link_stats::PathKind {
        use crate::link_stats::PathKind;
        match self {
            Self::Lan(_) => PathKind::Lan,
            Self::Direct(_) => PathKind::Direct,
            Self::Relay(_) => PathKind::Relay,
            Self::Unknown | Self::LanOpen(_) | Self::Other(_) => PathKind::Unknown,
        }
    }

    /// The device's address on it, when it is known to be an IP path: the
    /// address a sign-in names (P6-03). `None` through a relay, which
    /// hides it, and while not known.
    pub(super) fn remote_ip(&self) -> Option<std::net::IpAddr> {
        match self {
            Self::Lan(addr) | Self::Direct(addr) => Some(addr.ip()),
            _ => None,
        }
    }

    /// As a reply's `seen_path` tells the device: what its `wan` verdict
    /// was made of. [`LinkPath::LanOpen`] is not known there, as it is to
    /// the planner, with the LAN address found open.
    fn seen(&self) -> spoolframe_protocol::SeenPath {
        use spoolframe_protocol::{SeenPath, SeenPathKind};
        match self {
            Self::Lan(addr) => SeenPath::new(SeenPathKind::Lan, Some(*addr), None),
            Self::LanOpen(addr) => SeenPath::new(SeenPathKind::Unknown, Some(*addr), None),
            Self::Direct(addr) => SeenPath::new(SeenPathKind::Direct, Some(*addr), None),
            Self::Relay(url) => {
                SeenPath::new(SeenPathKind::Relay, None, Some(url::Url::from(url.clone())))
            }
            Self::Unknown | Self::Other(_) => SeenPath::new(SeenPathKind::Unknown, None, None),
        }
    }

    /// The path as a request reads it once, and plans, admits and answers
    /// with: its reply's `wan` ([`context::LinkReading::wan`]) and
    /// `seen_path` are of this one reading, so they never disagree.
    pub(super) fn reading(&self) -> context::LinkReading {
        context::LinkReading {
            on_lan: self.on_lan(),
            seen: self.seen(),
            shown: self.to_string(),
        }
    }
}

impl std::fmt::Display for LinkPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown => f.write_str("none"),
            Self::Lan(addr) => write!(f, "lan {addr}"),
            Self::LanOpen(addr) => write!(f, "lan {addr} (open)"),
            Self::Direct(addr) => write!(f, "direct {addr}"),
            Self::Relay(url) => write!(f, "relay {url}"),
            Self::Other(other) => f.write_str(other),
        }
    }
}

/// Whether a change of path from `before` to `now` is a move onto the
/// LAN: [`LinkPath::Unknown`], the path not known after a reconnect (#4), a
/// relay or a direct path off the LAN, then a LAN one.
pub(super) fn reached_lan(before: &LinkPath, now: &LinkPath) -> bool {
    !before.on_lan() && now.on_lan()
}

/// The path a connection goes by, of its `open` paths (each address, and
/// whether iroh selected it): [`going_by`]'s, else, with several open and
/// none selected, [`LinkPath::LanOpen`] for the first of them on the LAN. Only
/// when every one open is a relay or off the LAN is it not known.
pub(super) fn path_of(
    open: impl IntoIterator<Item = (iroh::TransportAddr, bool)>,
    uplink: &crate::uplink::Uplink,
) -> LinkPath {
    let open: Vec<_> = open.into_iter().collect();
    if let Some((addr, _)) = going_by(open.iter(), |(_, selected)| *selected) {
        return LinkPath::of(addr, uplink);
    }
    open.iter()
        .find_map(|(addr, _)| match LinkPath::of(addr, uplink) {
            LinkPath::Lan(ip) => Some(LinkPath::LanOpen(ip)),
            _ => None,
        })
        .unwrap_or(LinkPath::Unknown)
}

/// [`path_of`] `connection` now.
pub(super) fn path_now(
    connection: &iroh::endpoint::Connection,
    uplink: &crate::uplink::Uplink,
) -> LinkPath {
    let paths = connection.paths();
    path_of(
        paths
            .iter()
            .map(|p| (p.remote_addr().clone(), p.is_selected())),
        uplink,
    )
}

/// Follow the path `connection`'s packets go by, into `state`, and log
/// each change of it: at INFO once it has signed in (a move from a relay
/// to a direct path is a hole punched), else at DEBUG, as most
/// connections are an app checking in. The disconnect line names them
/// all either way.
///
/// A move onto the LAN from a path that was not ([`reached_lan`]), once
/// it has held [`LAN_HOLD`] ([`LanHold`]), lets go of the WAN places its
/// playbacks hold, by the connection's id, as the uplink knows them; each
/// is told, and its device plans it again for the LAN
/// ([`crate::uplink::Uplink::moved_onto_lan`]). The hold is acted on only
/// if the path read from the connection then is still on the LAN: iroh can
/// clear a selection with no event. A move off the LAN counts those plays
/// off it again ([`crate::uplink::Uplink::moved_off_lan`]).
pub(super) async fn log_paths(
    connection: iroh::endpoint::WeakConnectionHandle,
    mut events: iroh::endpoint::PathEventStream,
    state: std::sync::Weak<ConnectionState>,
) {
    use futures_util::StreamExt as _;
    use iroh::endpoint::PathEvent;
    let closed = connection.closed();
    tokio::pin!(closed);
    let mut hold = LanHold::default();
    loop {
        let due = hold.due();
        // Events first: of a move off the LAN and the hold falling due
        // together, the move is seen before the hold is acted on.
        let (event, due_now) = tokio::select! {
            biased;
            event = events.next() => match event {
                Some(event) => (Some(event), false),
                None => return,
            },
            _ = &mut closed => return,
            () = until(due) => (None, true),
        };
        let Some(state) = state.upgrade() else {
            return;
        };
        // Any other event may have left one path open, or taken away the
        // one this connection went by; the list says, as a lagged stream's
        // events do not. So does it when the hold falls due.
        let selected = match event {
            Some(PathEvent::Selected { remote_addr, .. }) => {
                LinkPath::of(&remote_addr, &state.uplink)
            }
            _ => match connection.upgrade() {
                Some(connection) => path_now(&connection, &state.uplink),
                None => return,
            },
        };
        let before = {
            let mut paths = state.paths.lock();
            let before = paths.last().cloned().unwrap_or(LinkPath::Unknown);
            if before == selected {
                None
            } else {
                if paths.len() < LOGGED_PATHS {
                    paths.push(selected.clone());
                } else if let Some(last) = paths.last_mut() {
                    *last = selected.clone();
                }
                Some(before)
            }
        };
        let now = std::time::Instant::now();
        if let Some(before) = &before {
            hold.moved(before, &selected, now);
            if before.on_lan() && !selected.on_lan() {
                state
                    .lan_held
                    .store(false, std::sync::atomic::Ordering::Release);
                state.uplink.moved_off_lan(state.id);
            }
        }
        if due_now && hold.held(now) && selected.on_lan() {
            state
                .lan_held
                .store(true, std::sync::atomic::Ordering::Release);
            state.uplink.moved_onto_lan(state.id);
        }
        let Some(before) = before else {
            continue;
        };
        state.path_is(&selected);
        state
            .switches
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // A phone on a cellular network can flip between two of its
        // addresses several times a second: the first change is logged,
        // then one line a [`crate::link_stats::PATH_LOG_EVERY`] counting
        // the rest.
        let Some(line) = state.path_log.lock().change(&selected.to_string(), now) else {
            continue;
        };
        let endpoint = state.peer.endpoint.fmt_short();
        let held = line.held;
        let between = line.between.join(" , ");
        if state.peer.was_signed_in() {
            tracing::info!(%endpoint, path = %selected, %before, held, %between, "connection path");
        } else {
            tracing::debug!(%endpoint, path = %selected, %before, held, %between, "connection path");
        }
    }
}

/// How long a move onto the LAN must hold before the connection's WAN
/// playbacks are planned again for it: a path that flips back and forth
/// re-plans nothing until it settles, and then once.
pub(super) const LAN_HOLD: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether a connection's move onto the LAN has held [`LAN_HOLD`], for
/// [`log_paths`]: each move is due once, and a move off the LAN before
/// then calls it off.
#[derive(Debug, Default)]
pub(super) struct LanHold {
    /// When the path moved onto the LAN, while that move is not yet acted
    /// on.
    since: Option<std::time::Instant>,
}

impl LanHold {
    /// The path went from `before` to `now`, at `at`. A move from one LAN
    /// path to another keeps the time the LAN was reached.
    fn moved(&mut self, before: &LinkPath, now: &LinkPath, at: std::time::Instant) {
        if reached_lan(before, now) {
            self.since = Some(at);
        } else if !now.on_lan() {
            self.since = None;
        }
    }

    /// When the move pending is due; `None` with none pending.
    fn due(&self) -> Option<std::time::Instant> {
        self.since.map(|since| since + LAN_HOLD)
    }

    /// Whether, at `at`, the move pending has held: true once per move.
    fn held(&mut self, at: std::time::Instant) -> bool {
        match self.due() {
            Some(due) if at >= due => {
                self.since = None;
                true
            }
            _ => false,
        }
    }
}

/// Wait until `due`; forever with none.
pub(super) async fn until(due: Option<std::time::Instant>) {
    match due {
        Some(due) => tokio::time::sleep_until(due.into()).await,
        None => std::future::pending().await,
    }
}

/// Read `connection`'s counters and the path it goes by now, for
/// [`watch_link`].
pub(super) fn link_reading(
    connection: &iroh::endpoint::Connection,
    state: &ConnectionState,
    sent_by_path: &mut HashMap<String, u64>,
) -> (crate::link_stats::Counters, crate::link_stats::PathNow) {
    let stats = connection.stats();
    let paths = connection.paths();
    // The path as the planner reads it: the link line and the metrics
    // name the same one.
    let link = state.path();
    let mut path = crate::link_stats::PathNow {
        open: paths.len(),
        name: link.to_string(),
        kind: link.kind(),
        ..Default::default()
    };
    let mut congestion_events = 0;
    let mut seen = HashMap::with_capacity(paths.len());
    for p in paths.iter() {
        let s = p.stats();
        congestion_events += s.congestion_events;
        if link.is(p.remote_addr()) {
            path.rtt = s.rtt;
            path.cwnd = s.cwnd;
            path.mtu = s.current_mtu;
        }
        // What each open path sent since the last reading: which one
        // carries a play, whatever iroh selected.
        let name = LinkPath::of(p.remote_addr(), &state.uplink).to_string();
        let sent = s.udp_tx.bytes;
        let before = sent_by_path.get(&name).copied().unwrap_or(0);
        tracing::debug!(
            target: "spoolframe_server::link",
            endpoint = %state.peer.endpoint.fmt_short(),
            path = %name,
            selected = p.is_selected(),
            sent_bytes = sent.saturating_sub(before),
            "link path"
        );
        seen.insert(name, sent);
    }
    *sent_by_path = seen;
    let counters = crate::link_stats::Counters {
        sent_bytes: stats.udp_tx.bytes,
        sent_datagrams: stats.udp_tx.datagrams,
        received_bytes: stats.udp_rx.bytes,
        lost_packets: stats.lost_packets,
        lost_bytes: stats.lost_bytes,
        congestion_events,
        path_switches: state.switches.load(std::sync::atomic::Ordering::Relaxed),
    };
    (counters, path)
}

/// Every [`crate::link_stats::EVERY`], count what `connection` carried into
/// the metrics; and while its device has a playback open, log it and add
/// it to those playbacks' link totals: for telling a link too slow for the
/// film from a relay or from a path that will not hold still.
pub(super) async fn watch_link(
    connection: iroh::endpoint::WeakConnectionHandle,
    endpoint: spoolframe_protocol::EndpointKey,
    state: std::sync::Weak<ConnectionState>,
    playbacks: Arc<crate::playback::Playbacks>,
) {
    // Weak, as for the path log: this task must not keep the connection
    // open.
    let closed = connection.closed();
    tokio::pin!(closed);
    let mut ticks = tokio::time::interval(crate::link_stats::EVERY);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The reading an interval starts from, and when; none while no
    // playback is open, so an idle stretch is not counted.
    let mut from: Option<(crate::link_stats::Counters, std::time::Instant)> = None;
    // Each open path's bytes sent at the last reading, by its name.
    let mut sent_by_path = HashMap::new();
    loop {
        tokio::select! {
            _ = ticks.tick() => {}
            _ = &mut closed => return,
        }
        let Some(state) = state.upgrade() else {
            return;
        };
        let Some(live) = connection.upgrade() else {
            return;
        };
        state.count_link(&live, true);
        if !playbacks.live_on(&endpoint) {
            from = None;
            continue;
        }
        let now = std::time::Instant::now();
        let (counters, path) = link_reading(&live, &state, &mut sent_by_path);
        drop(live);
        let Some((before, at)) = from.replace((counters, now)) else {
            continue;
        };
        let interval = crate::link_stats::Interval::between(
            &before,
            &counters,
            now.saturating_duration_since(at).as_secs_f64(),
        );
        playbacks.record_link(&endpoint, &interval, &path);
        tracing::info!(
            target: "spoolframe_server::link",
            endpoint = %state.peer.endpoint.fmt_short(),
            path = %path.name,
            rtt_ms = path.rtt.as_millis() as u64,
            cwnd_kb = path.cwnd / 1024,
            mtu = path.mtu,
            open_paths = path.open,
            send_mbps = %format_args!("{:.2}", interval.send_mbps()),
            recv_mbps = %format_args!("{:.2}", interval.receive_mbps()),
            lost_pct = %format_args!("{:.2}", interval.loss_percent()),
            lost_packets = interval.lost_packets,
            congestion = interval.congestion_events,
            switches = interval.path_switches,
            "link"
        );
    }
}

/// The server's own address on `state`'s path now, when that path is on
/// the LAN (PX-49): what an HTTP playback URL names, so a receiver on the
/// client's network reaches the server as the client did. `None` through
/// a relay, over the Internet, and while the path is not known: the same
/// reading of the path as the planner's ([`LinkPath::on_lan`]). The route
/// is looked up on the blocking pool when iroh does not know the local
/// address.
pub(super) async fn lan_address(
    connection: &Connection,
    state: &ConnectionState,
) -> Option<std::net::IpAddr> {
    let link = state.path();
    let local = {
        let paths = connection.paths();
        lan_local(
            &link,
            paths.iter().map(|p| {
                let local = match p.local_addr() {
                    iroh::endpoint::LocalTransportAddr::Ip(Some(ip)) => Some(*ip),
                    _ => None,
                };
                (p.remote_addr().clone(), local)
            }),
        )?
    };
    match local {
        LanLocal::Known(ip) => Some(ip),
        LanLocal::Route(remote) => tokio::task::spawn_blocking(move || route_from(remote))
            .await
            .ok()
            .flatten(),
    }
}

/// This server's address on a LAN path, for [`lan_address`].
#[derive(Debug, PartialEq, Eq)]
pub(super) enum LanLocal {
    /// The path's own local address.
    Known(std::net::IpAddr),
    /// Not known on this host: the address the kernel would send to this
    /// device from.
    Route(std::net::SocketAddr),
}

/// Of the `open` paths (each remote address, and its local one when
/// known), the local address of the one `link` is, when it is on the LAN.
pub(super) fn lan_local(
    link: &LinkPath,
    open: impl IntoIterator<Item = (iroh::TransportAddr, Option<std::net::IpAddr>)>,
) -> Option<LanLocal> {
    let LinkPath::Lan(remote) = link else {
        return None;
    };
    let local = open
        .into_iter()
        .find(|(addr, _)| matches!(addr, iroh::TransportAddr::Ip(ip) if ip == remote))
        .and_then(|(_, local)| local)
        .filter(|ip| !ip.is_unspecified());
    Some(match local {
        Some(ip) => LanLocal::Known(ip.to_canonical()),
        None => LanLocal::Route(*remote),
    })
}

/// This host's address that packets to `remote` leave from. Nothing is
/// sent: connecting a UDP socket only picks the route.
pub(super) fn route_from(remote: std::net::SocketAddr) -> Option<std::net::IpAddr> {
    let any: std::net::SocketAddr = if remote.is_ipv4() {
        (std::net::Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let socket = std::net::UdpSocket::bind(any).ok()?;
    socket.connect(remote).ok()?;
    let ip = socket.local_addr().ok()?.ip().to_canonical();
    (!ip.is_unspecified()).then_some(ip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_path_selected_is_the_one_gone_by() {
        let open = [(1, false), (2, true), (3, false)];
        assert_eq!(going_by(open, |p| p.1), Some((2, true)));
        assert_eq!(going_by([(2, true), (3, false)], |p| p.1), Some((2, true)));
    }

    #[test]
    fn with_none_selected_the_only_path_open_is_the_one_gone_by() {
        assert_eq!(going_by([(1, false)], |p| p.1), Some((1, false)));
    }

    /// A LAN path beside a relay, with none selected, may not be what
    /// carries the film: it is no reason to spare it the WAN limit.
    #[test]
    fn with_none_selected_of_several_no_path_is_known() {
        assert_eq!(going_by([(1, false), (2, false)], |p| p.1), None);
    }

    /// The LAN of these tests: 192.168.1.0/24 by `network.lan_prefixes`,
    /// 203.0.113.0/24 off it by `network.wan_prefixes`, whatever this
    /// host's own subnets.
    fn test_uplink() -> crate::uplink::Uplink {
        crate::uplink::Uplink::new(crate::uplink::UplinkSettings {
            lan_prefixes: vec!["192.168.1.0/24".parse().unwrap()],
            wan_prefixes: vec!["203.0.113.0/24".parse().unwrap()],
            ..Default::default()
        })
    }

    fn ip_path(addr: &str) -> iroh::TransportAddr {
        iroh::TransportAddr::Ip(addr.parse().unwrap())
    }

    fn relay_path() -> iroh::TransportAddr {
        iroh::TransportAddr::Relay("https://relay.example/".parse().unwrap())
    }

    fn lan(addr: &str) -> LinkPath {
        LinkPath::Lan(addr.parse().unwrap())
    }

    fn direct(addr: &str) -> LinkPath {
        LinkPath::Direct(addr.parse().unwrap())
    }

    /// The Apple TV of 0.22: a new connection beside its lingering older
    /// one, a relay and its LAN address open on it, iroh selecting none.
    /// noq may send on the relay then: it is not the LAN, and is planned
    /// off it, though the log and the metrics' name keep the LAN address
    /// seen open.
    #[test]
    fn with_none_selected_an_open_lan_path_is_not_the_lan() {
        let uplink = test_uplink();
        let path = path_of(
            [(relay_path(), false), (ip_path("192.168.1.7:54983"), false)],
            &uplink,
        );
        assert_eq!(
            path,
            LinkPath::LanOpen("192.168.1.7:54983".parse().unwrap())
        );
        assert!(!path.on_lan());
        assert_eq!(path.reading().wan(), Some(true));
        assert_eq!(path.kind(), crate::link_stats::PathKind::Unknown);
        // Its name says it was not selected.
        assert_eq!(path.to_string(), "lan 192.168.1.7:54983 (open)");
    }

    /// With none selected, and only relays and addresses off the LAN
    /// open, the path is not known, and is not the LAN.
    #[test]
    fn with_none_selected_and_none_open_on_the_lan_no_path_is_known() {
        let uplink = test_uplink();
        let path = path_of(
            [(relay_path(), false), (ip_path("203.0.113.9:4433"), false)],
            &uplink,
        );
        assert_eq!(path, LinkPath::Unknown);
        assert!(!path.on_lan());
        assert_eq!(path.to_string(), "none");
    }

    /// The path iroh selected is the one gone by, even off the LAN with a
    /// LAN one open beside it: the open ones count only with none selected.
    #[test]
    fn a_selected_path_wins_over_an_open_lan_one() {
        let uplink = test_uplink();
        let path = path_of(
            [
                (ip_path("192.168.1.7:54983"), false),
                (ip_path("203.0.113.9:4433"), true),
            ],
            &uplink,
        );
        assert_eq!(path, direct("203.0.113.9:4433"));
        let only = path_of([(ip_path("192.168.1.7:54983"), false)], &uplink);
        assert_eq!(only, lan("192.168.1.7:54983"));
        assert_eq!(path_of([], &uplink), LinkPath::Unknown);
    }

    /// A path that turns out to be the LAN after none was known (#4), or
    /// after a relay, the WAN or a LAN path only found open, is a move onto
    /// it; a LAN path moving to another LAN path, or off the LAN, is not.
    #[test]
    fn a_path_known_to_be_the_lan_after_one_that_was_not_is_reached() {
        let relay = LinkPath::Relay("https://relay.example/".parse().unwrap());
        let home = lan("192.168.1.5:4433");
        assert!(reached_lan(&LinkPath::Unknown, &home));
        assert!(reached_lan(&relay, &home));
        assert!(reached_lan(&direct("203.0.113.9:4433"), &home));
        // A LAN path only found open is not the LAN; selected, it is
        // reached.
        let open = LinkPath::LanOpen("192.168.1.5:4433".parse().unwrap());
        assert!(!reached_lan(&LinkPath::Unknown, &open));
        assert!(reached_lan(&open, &home));
        assert!(!reached_lan(&home, &lan("192.168.1.6:4433")));
        assert!(!reached_lan(&home, &relay));
        assert!(!reached_lan(
            &LinkPath::Unknown,
            &direct("203.0.113.9:4433")
        ));
    }

    /// A reply's `seen_path` is the path the verdict was made of, and the
    /// two agree for every path: a LAN path found open is not known, with
    /// its address; a relay names its URL and no address; a path not known
    /// names nothing.
    #[test]
    fn the_path_seen_is_told_as_the_verdict_takes_it() {
        use spoolframe_protocol::{SeenPath, SeenPathKind};
        let open = LinkPath::LanOpen("192.168.1.7:54983".parse().unwrap());
        assert_eq!(
            open.seen(),
            SeenPath::new(
                SeenPathKind::Unknown,
                Some("192.168.1.7:54983".parse().unwrap()),
                None,
            )
        );
        for path in [
            open,
            lan("192.168.1.7:54983"),
            direct("203.0.113.9:4433"),
            LinkPath::Relay("https://relay.example/".parse().unwrap()),
            LinkPath::Unknown,
            LinkPath::Other("custom".into()),
        ] {
            assert_eq!(
                path.reading().wan() == Some(false),
                path.seen().kind == SeenPathKind::Lan,
                "{path}"
            );
        }
        assert_eq!(direct("203.0.113.9:4433").seen().kind, SeenPathKind::Direct);
        let relay = LinkPath::Relay("https://relay.example/".parse().unwrap()).seen();
        assert_eq!(
            (relay.kind, relay.addr, relay.relay.map(String::from)),
            (
                SeenPathKind::Relay,
                None,
                Some("https://relay.example/".into())
            )
        );
        assert_eq!(
            LinkPath::Unknown.seen(),
            SeenPath::new(SeenPathKind::Unknown, None, None)
        );
    }

    /// An HTTP URL names this server's address on the path the planner
    /// reads, when it is the LAN: that path's own local address, else the
    /// route to the device. Not for a LAN path only found open, a relay,
    /// or a path off the LAN, whatever else is open.
    #[test]
    fn an_http_url_names_the_local_address_of_the_lan_path_the_planner_reads() {
        let local: std::net::IpAddr = "192.168.1.2".parse().unwrap();
        let open = || {
            [
                (relay_path(), None),
                (ip_path("192.168.1.7:54983"), Some(local)),
            ]
        };
        assert_eq!(
            lan_local(&lan("192.168.1.7:54983"), open()),
            Some(LanLocal::Known(local))
        );
        assert_eq!(
            lan_local(
                &lan("192.168.1.7:54983"),
                [(ip_path("192.168.1.7:54983"), None)]
            ),
            Some(LanLocal::Route("192.168.1.7:54983".parse().unwrap()))
        );
        let lan_open = LinkPath::LanOpen("192.168.1.7:54983".parse().unwrap());
        assert_eq!(lan_local(&lan_open, open()), None);
        assert_eq!(lan_local(&LinkPath::Unknown, open()), None);
        assert_eq!(lan_local(&direct("203.0.113.9:4433"), open()), None);
    }

    /// A sign-in names the device's address of the path the planner reads:
    /// none through a relay or while not known.
    #[test]
    fn the_device_s_address_is_of_the_path_the_planner_reads() {
        assert_eq!(
            lan("192.168.1.7:54983").remote_ip(),
            Some("192.168.1.7".parse().unwrap())
        );
        assert_eq!(
            LinkPath::LanOpen("192.168.1.7:54983".parse().unwrap()).remote_ip(),
            None
        );
        assert_eq!(
            LinkPath::Relay("https://relay.example/".parse().unwrap()).remote_ip(),
            None
        );
    }

    /// A move onto the LAN is acted on once it has held [`LAN_HOLD`], and
    /// once only; a move from one LAN path to another keeps its time.
    #[test]
    fn a_move_onto_the_lan_is_due_once_it_has_held() {
        let at = std::time::Instant::now();
        let secs = |s: f64| at + Duration::from_secs_f64(s);
        let mut hold = LanHold::default();
        assert_eq!(hold.due(), None);
        hold.moved(&LinkPath::Unknown, &lan("192.168.1.5:4433"), at);
        hold.moved(
            &lan("192.168.1.5:4433"),
            &lan("192.168.1.6:4433"),
            secs(1.0),
        );
        assert!(!hold.held(secs(1.9)));
        assert!(hold.held(secs(2.0)));
        assert!(!hold.held(secs(10.0)), "once per move");
        assert_eq!(hold.due(), None);
    }

    /// A path that flips off the LAN and back is acted on only once it
    /// has settled on it, and then once.
    #[test]
    fn a_flapping_path_is_acted_on_once_it_settles_on_the_lan() {
        let at = std::time::Instant::now();
        let secs = |s: f64| at + Duration::from_secs_f64(s);
        let relay = LinkPath::Relay("https://relay.example/".parse().unwrap());
        let home = lan("192.168.1.5:4433");
        let mut hold = LanHold::default();
        hold.moved(&LinkPath::Unknown, &home, at);
        hold.moved(&home, &relay, secs(1.0));
        assert_eq!(hold.due(), None, "called off");
        hold.moved(&relay, &home, secs(1.5));
        assert!(!hold.held(secs(2.0)));
        assert!(hold.held(secs(3.5)));
        assert!(!hold.held(secs(3.6)));
    }

    /// The Apple TV of 0.22, as the server decides it: a play admitted
    /// while the path was not known holds a WAN place with no limit set;
    /// once the LAN path has held, the play lets go of it and is told,
    /// once, so its device plans it again, now as a LAN play.
    #[test]
    fn a_play_planned_with_the_path_unknown_is_planned_again_once_the_lan_holds() {
        let uplink = test_uplink();
        let at = std::time::Instant::now();
        let before = LinkPath::Unknown;
        assert!(!before.on_lan(), "planned as WAN");
        let seven = ConnectionId::next();
        uplink.started("play", crate::uplink::Class::Owner, seven, None);
        let mut hold = LanHold::default();
        let home = lan("192.168.1.7:54983");
        hold.moved(&before, &home, at);
        let mut act = |now| {
            if hold.held(now) && home.on_lan() {
                uplink.moved_onto_lan(seven);
            }
        };
        act(at + Duration::from_secs(1));
        assert_eq!(uplink.wan_streams(), 1, "not yet held");
        act(at + LAN_HOLD);
        assert_eq!(uplink.wan_streams(), 0);
        assert_eq!(
            uplink.rebalance(),
            vec![crate::uplink::Told {
                handle: "play".into(),
                connection: seven,
                max_bitrate: None,
            }]
        );
        act(at + LAN_HOLD * 3);
        assert!(uplink.rebalance().is_empty(), "told once");
    }

    #[test]
    fn with_no_path_open_none_is_known() {
        assert_eq!(going_by([(1, false); 0], |p| p.1), None);
    }
}
