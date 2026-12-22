//! A playback's control transaction (RFC-016 §3.5), called with no
//! handler before it: controls of one playback are taken one at a time,
//! each checked against the revision the one before it left. The
//! playback plays from a stand-in paired server that holds each control
//! until the test lets it go, so the race is the test's to order: no
//! sleep decides it.
//!
//! And the vod service's order where a handler keeps something of a
//! playback: a start publishes before anything can end it, and a URL for
//! HTTP is looked for only for a playback found.

use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures_util::poll;
use spoolframe_protocol::{
    ManifestKind, MediaRead, PlaybackHandle, PlaybackPlan, Quality, SeenPath, SeenPathKind,
    Selection, SessionId,
};
use spoolframe_server::playback::{
    FirstSegment, Holder, Opened, OriginChanged, OriginCommand, OriginError, OriginEvent,
    OriginEvents, OriginRead, OriginSubtitle, PlaybackTrace, Playbacks, Played, RemoteOrigin,
    Shown, Source, StartTimes, Viewer,
};
use spoolframe_server::principal::{Principal, Who};
use spoolframe_server::store::federation::PeerId;
use spoolframe_server::store::sessions::SessionUser;
use spoolframe_server::test_support::movie;
use spoolframe_services::context::{Caller, ClientInfo, Link, LinkReading, Negotiated, Seat};
use spoolframe_services::vod::{Control, Controlled, VodError};
use spoolframe_types::{Platform, Role};
use tokio::sync::Semaphore;

use crate::support::TestServer;

/// A paired server's playback that holds each control it is asked until
/// the test lets one through ([`Origin::release`]), and keeps what it was
/// asked.
#[derive(Debug)]
struct Origin {
    asked: parking_lot::Mutex<Vec<String>>,
    gate: Semaphore,
}

impl Origin {
    /// One that lets no control through yet.
    fn holding() -> Arc<Self> {
        Arc::new(Self {
            asked: Default::default(),
            gate: Semaphore::new(0),
        })
    }

    /// How many controls reached it.
    fn asked(&self) -> usize {
        self.asked.lock().len()
    }

    /// Let `n` controls through.
    fn release(&self, n: usize) {
        self.gate.add_permits(n);
    }
}

#[async_trait::async_trait]
impl RemoteOrigin for Origin {
    fn peer(&self) -> &PeerId {
        static PEER: std::sync::LazyLock<PeerId> =
            std::sync::LazyLock::new(|| PeerId::from("sa".to_owned()));
        &PEER
    }

    fn revision(&self) -> u64 {
        0
    }

    async fn control(&self, command: OriginCommand) -> Result<OriginChanged, OriginError> {
        self.asked.lock().push(format!("{command:?}"));
        self.gate.acquire().await.unwrap().forget();
        Ok(match command {
            OriginCommand::Seek { .. } => OriginChanged::Seeked { epoch: 1 },
            _ => OriginChanged::Done,
        })
    }

    async fn manifest(&self, _: ManifestKind, _: u32) -> Result<String, OriginError> {
        unimplemented!("not read")
    }

    async fn subtitle(&self, _: u64, _: Option<u64>) -> Result<OriginSubtitle, OriginError> {
        unimplemented!("not read")
    }

    async fn subtitle_segment(&self, _: u32) -> Result<Vec<u8>, OriginError> {
        unimplemented!("not read")
    }

    async fn read(&self, _: &MediaRead) -> Result<OriginRead, OriginError> {
        unimplemented!("not read")
    }

    fn events(&self) -> Box<dyn OriginEvents> {
        Box::new(Quiet)
    }
}

/// An origin that tells nothing.
struct Quiet;

#[async_trait::async_trait]
impl OriginEvents for Quiet {
    async fn next(&mut self) -> Option<OriginEvent> {
        std::future::pending().await
    }
}

/// A device on the LAN, always.
struct OnLan;

impl Link for OnLan {
    fn reading(&self) -> LinkReading {
        LinkReading {
            on_lan: true,
            seen: SeenPath::new(SeenPathKind::Lan, None, None),
            shown: "lan".into(),
        }
    }

    fn lan_held(&self) -> bool {
        true
    }
}

/// Alice, added to `server`, on her device.
async fn alice(server: &TestServer) -> Caller {
    let user = server
        .store
        .add_user("alice", None, "phc", Role::Consumer)
        .await
        .unwrap();
    Caller {
        who: Who::Local(SessionUser {
            user,
            username: "alice".into(),
            display_name: "alice".into(),
            role: Role::Consumer,
            pin_required: false,
            authenticated_at: 0,
            signed_in_with: None,
            password_change_only: false,
        }),
        session: SessionId::from("session"),
        device: iroh::SecretKey::from_bytes(&[7; 32]).public(),
        origin: spoolframe_server::connection_id::ConnectionId::next(),
        unlocked: true,
        client: ClientInfo {
            platform: Platform::Linux,
            device_name: None,
            client_name: "test".into(),
            language: None,
        },
        negotiated: Negotiated::default(),
        hidden: Arc::default(),
    }
}

/// Alice's device, and a playback of the film it holds, played from
/// `origin`, at revision 0.
async fn playing(server: &TestServer, origin: Arc<Origin>) -> (Caller, PlaybackHandle) {
    let caller = alice(server).await;
    let user = caller.who.local().unwrap().user;
    let endpoint = caller.device.to_string();
    let handle = server.services.playbacks.start(
        Playbacks::new_handle().unwrap(),
        Opened {
            trace: PlaybackTrace::untraced(),
            viewer: Viewer {
                user_id: Principal::LocalUser(user).to_string(),
                username: "alice".into(),
                display_name: "alice".into(),
                device_name: None,
                client_name: "test".into(),
                platform: Platform::Linux,
            },
            shown: Shown {
                title: "Alien".into(),
                subtitle: None,
                duration_ms: None,
            },
            planned: PlaybackPlan::Unknown,
            session: caller.session.clone(),
            endpoint: endpoint.parse().unwrap(),
            item: movie().id().clone(),
            selection: Selection::default(),
            path: PathBuf::new(),
            size: 0,
            file: None,
            subtitle: None,
            conversion: None,
            source: Source::Film,
            quality: Quality::default(),
            display: None,
            capabilities: None,
            holder: Holder::Endpoint(endpoint),
            remote: Some(origin),
            video_size: None,
            start: Arc::new(parking_lot::Mutex::new(StartTimes {
                plan: Duration::ZERO,
                keyframes: None,
                first_segment: FirstSegment::Direct,
            })),
            requested: Instant::now(),
            connection: caller.origin,
            played: Played {
                principal: Principal::LocalUser(user),
                item: movie(),
                title_key: Vec::new(),
                duration: None,
                credits: None,
                from: Duration::ZERO,
                source: None,
            },
        },
    );
    (caller, handle)
}

/// Two seeks at revision 0 at once: the first takes the playback and
/// holds it while its paired server answers; the second waits for it,
/// never reaching that server, and is then told the revision the first
/// left. Fails if a control checked its revision without the playback's
/// lock: the second would pass at 0 and be passed on too.
#[tokio::test]
async fn two_controls_at_once_are_taken_one_after_the_other() {
    let server = TestServer::start("vod-control-two-at-once").await;
    let origin = Origin::holding();
    let (caller, handle) = playing(&server, origin.clone()).await;
    {
        let seat = Seat {
            connection: caller.origin,
            link: &OnLan,
        };
        let vod = server.services.vod();
        let seek = |position_ms| {
            vod.control(
                &caller,
                &seat,
                &handle,
                Some(0),
                Control::Seek { position_ms },
            )
        };
        let mut first = pin!(seek(1_000));
        let mut second = pin!(seek(2_000));
        // Each polled as far as it goes: the first to the paired server,
        // which holds it; the second to wherever it waits.
        assert!(poll!(&mut first).is_pending());
        assert_eq!(origin.asked(), 1);
        assert!(poll!(&mut second).is_pending());
        assert_eq!(
            origin.asked(),
            1,
            "the second control reached the paired server while the first held the playback"
        );
        origin.release(2);
        assert_eq!(first.await.unwrap(), Controlled::Seeked { epoch: 1 });
        let refused = second.await;
        assert!(
            matches!(refused, Err(VodError::RevisionConflict(1))),
            "{refused:?}"
        );
        assert_eq!(origin.asked(), 1);
        assert_eq!(server.services.playbacks.revision_of(&handle), Some(1));
    }
    server.stop().await;
}

/// A stop at revision 0 while a seek at 0 is with the paired server: the
/// stop waits, so the playback is not ended under the seek, and is then
/// refused at the revision the seek left. A stop at that revision ends
/// it. Fails if a stop checked its revision without the playback's lock.
#[tokio::test]
async fn a_stop_waits_for_a_control_under_way_and_is_held_to_its_revision() {
    let server = TestServer::start("vod-control-stop-races").await;
    let origin = Origin::holding();
    let (caller, handle) = playing(&server, origin.clone()).await;
    {
        let seat = Seat {
            connection: caller.origin,
            link: &OnLan,
        };
        let vod = server.services.vod();
        let told = AtomicBool::new(false);
        let stop = |revision| {
            let told = &told;
            vod.control(
                &caller,
                &seat,
                &handle,
                Some(revision),
                Control::Stop {
                    before_end: Box::new(move || told.store(true, Ordering::SeqCst)),
                },
            )
        };
        let mut seek = pin!(vod.control(
            &caller,
            &seat,
            &handle,
            Some(0),
            Control::Seek { position_ms: 1_000 },
        ));
        let mut stopping = pin!(stop(0));
        assert!(poll!(&mut seek).is_pending());
        assert!(poll!(&mut stopping).is_pending());
        assert!(
            server.services.playbacks.item(&handle).is_some(),
            "the stop ended the playback while a seek of it was under way"
        );
        assert!(!told.load(Ordering::SeqCst));
        origin.release(1);
        assert_eq!(seek.await.unwrap(), Controlled::Seeked { epoch: 1 });
        let refused = stopping.await;
        assert!(
            matches!(refused, Err(VodError::RevisionConflict(1))),
            "{refused:?}"
        );
        assert!(server.services.playbacks.item(&handle).is_some());
        assert!(!told.load(Ordering::SeqCst));
        assert_eq!(stop(1).await.unwrap(), Controlled::Done);
        assert!(told.load(Ordering::SeqCst));
        assert!(server.services.playbacks.item(&handle).is_none());
    }
    server.stop().await;
}

/// `step` of a test, which must finish: a failure if it has not within
/// [`MUST_FINISH`], never a test that hangs (nextest ends none).
async fn bounded<T>(step: &str, f: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(MUST_FINISH, f)
        .await
        .unwrap_or_else(|_| panic!("{step} did not finish"))
}

/// How long a step that waits on nothing held may take. Under the
/// catalog gate's own wait, which would otherwise let a held save go.
const MUST_FINISH: Duration = Duration::from_secs(3);

/// Polls `progress`, a progress report, until its watch-state save waits
/// in the catalog `gate` holds: as a Plex that is slow to answer.
async fn until_saving<F: std::future::Future + Unpin>(
    progress: &mut F,
    gate: &spoolframe_server::test_support::Gate,
) {
    bounded("the report reaching the catalog", async {
        while gate.most() == 0 {
            assert!(
                poll!(&mut *progress).is_pending(),
                "the report did not wait"
            );
            tokio::task::yield_now().await;
        }
    })
    .await;
}

/// A media read of a playback while its progress report's save waits on
/// the catalog: the read takes the playback's lock at once, and the report
/// is saved once the catalog answers. Fails if a report held the
/// playback's lock across its save: the read would wait for the catalog.
#[tokio::test]
async fn a_read_does_not_wait_for_a_progress_report_s_save() {
    let server = TestServer::start("vod-control-read-during-progress").await;
    let (caller, handle) = playing(&server, Origin::holding()).await;
    // Opens once a second call is in flight beside the report's.
    let gate = spoolframe_server::test_support::Gate::new(2);
    server.catalog.hold(gate.clone());
    {
        let seat = Seat {
            connection: caller.origin,
            link: &OnLan,
        };
        let vod = server.services.vod();
        let mut progress = pin!(vod.control(
            &caller,
            &seat,
            &handle,
            None,
            Control::Progress {
                sequence: 1,
                position_ms: 60_000,
            },
        ));
        until_saving(&mut progress, &gate).await;
        // What every media read takes before it answers. The report is not
        // polled meanwhile: its save stays held, so a read that waits for
        // it never finishes.
        let read = vod.hold_revision(&caller.device, &handle, &caller.session, 0);
        drop(
            bounded("a read during the report's save", read)
                .await
                .unwrap(),
        );
        // The catalog answers: the report is saved.
        let film = movie();
        let (saved, _) = bounded("the report once the catalog answers", async {
            tokio::join!(
                progress,
                spoolframe_server::catalog::scope::whole(
                    "the test's own read, beside the report's",
                    spoolframe_catalog::Catalog::item(&*server.catalog, film.id()),
                ),
            )
        })
        .await;
        assert_eq!(saved.unwrap(), Controlled::Done);
    }
    server.stop().await;
}

/// A stop while a progress report's save waits on the catalog: the stop
/// waits for that save, so the report is never written after the stop's
/// own. Reports do not take the playback's lock, so this fails if a stop
/// did not wait for a report under way by their own.
#[tokio::test]
async fn a_stop_waits_for_a_progress_report_under_way() {
    let server = TestServer::start("vod-control-stop-during-progress").await;
    let (caller, handle) = playing(&server, Origin::holding()).await;
    let gate = spoolframe_server::test_support::Gate::new(2);
    server.catalog.hold(gate.clone());
    {
        let seat = Seat {
            connection: caller.origin,
            link: &OnLan,
        };
        let vod = server.services.vod();
        let mut progress = pin!(vod.control(
            &caller,
            &seat,
            &handle,
            None,
            Control::Progress {
                sequence: 1,
                position_ms: 60_000,
            },
        ));
        until_saving(&mut progress, &gate).await;
        let mut stopping = pin!(vod.control(
            &caller,
            &seat,
            &handle,
            Some(0),
            Control::Stop {
                before_end: Box::new(|| ()),
            },
        ));
        assert!(poll!(&mut stopping).is_pending());
        assert!(
            server.services.playbacks.item(&handle).is_some(),
            "the stop ended the playback while a report's save was under way"
        );
        let film = movie();
        let (saved, _) = bounded("the report once the catalog answers", async {
            tokio::join!(
                &mut progress,
                spoolframe_server::catalog::scope::whole(
                    "the test's own read, beside the report's",
                    spoolframe_catalog::Catalog::item(&*server.catalog, film.id()),
                ),
            )
        })
        .await;
        assert_eq!(saved.unwrap(), Controlled::Done);
        assert_eq!(
            bounded("the stop after the report", stopping)
                .await
                .unwrap(),
            Controlled::Done
        );
        assert!(server.services.playbacks.item(&handle).is_none());
    }
    server.stop().await;
}

/// Ends every playback of `session` as `"playback started"` is logged:
/// an end that lands in a start's bookkeeping, after its playback is
/// open and before the start returns.
struct EndAtStartedLog {
    playbacks: Arc<Playbacks>,
    session: SessionId,
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for EndAtStartedLog {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Message(bool);
        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" && format!("{value:?}") == "playback started" {
                    self.0 = true;
                }
            }
        }
        let mut started = Message(false);
        event.record(&mut started);
        if started.0 {
            self.playbacks.end_session(&self.session);
        }
    }
}

/// A playback ended while its start is still logging and timing it: the
/// handler kept it at publication, so the end finds it, is told, and
/// leaves nothing kept. Fails if what is kept of a start is kept only
/// once the start returns: the end would find nothing and the handle
/// stay kept for good.
#[tokio::test]
async fn an_end_during_a_start_s_bookkeeping_is_told_and_nothing_stays_kept() {
    use tracing_subscriber::layer::SubscriberExt;

    let server = TestServer::start("vod-start-end-in-bookkeeping").await;
    server.write_media(4096);
    let mut caller = alice(&server).await;
    caller.negotiated.capabilities = Some(Arc::new(crate::support::mkv_capabilities()));
    // What client/1 keeps of a paired server's user's playback, and what
    // its end hook tells.
    let kept = Arc::new(parking_lot::Mutex::new(std::collections::HashSet::new()));
    let told = Arc::new(parking_lot::Mutex::new(Vec::new()));
    server.services.playbacks.on_end(Box::new({
        let (kept, told) = (kept.clone(), told.clone());
        move |handle| {
            if kept.lock().remove(handle) {
                told.lock().push(handle.to_owned());
            }
        }
    }));
    let subscriber = tracing_subscriber::registry().with(EndAtStartedLog {
        playbacks: server.services.playbacks.clone(),
        session: caller.session.clone(),
    });
    let logging = tracing::subscriber::set_default(subscriber);
    let seat = Seat {
        connection: caller.origin,
        link: &OnLan,
    };
    let start = spoolframe_services::vod::Start {
        id: movie().id().clone(),
        selection: None,
        start_ms: None,
        bitmap: Default::default(),
        quality: Quality::default(),
        display: None,
        capabilities: None,
        onward_share: None,
        source: None,
    };
    let published = |handle: &PlaybackHandle| {
        kept.lock().insert(handle.as_str().to_owned());
    };
    let (started, _span) = server
        .services
        .vod()
        .start(&caller, &seat, start, published)
        .await;
    let handle = started.unwrap().handle;
    assert!(
        server.services.playbacks.item(&handle).is_none(),
        "the end in the start's bookkeeping did not end it"
    );
    assert_eq!(
        *told.lock(),
        std::slice::from_ref(&handle.as_str()),
        "its end was not told"
    );
    assert!(kept.lock().is_empty(), "an ended playback stayed kept");
    drop(logging);
    server.stop().await;
}

/// The port that makes no URL: never reached for a playback not found.
#[derive(Debug)]
struct NoUrls;

impl spoolframe_server::services::PlaybackUrls for NoUrls {
    fn url(
        &self,
        _: &PlaybackHandle,
        _: &spoolframe_server::playback::Playback,
        _: Option<std::net::IpAddr>,
        _: &[spoolframe_server::announce::Interface],
    ) -> Result<String, spoolframe_protocol::experimental::HttpPlaybackRefusal> {
        unreachable!("no playback to make a URL of")
    }

    fn holds(&self, _: &str) -> bool {
        false
    }
}

/// A URL asked for a handle that names no playback is refused as no such
/// playback before the device's LAN address is looked for, a probe on
/// the blocking pool. Fails if the address is looked for first.
#[tokio::test]
async fn a_url_for_no_playback_looks_for_no_lan_address() {
    use spoolframe_protocol::experimental::HttpPlaybackRefusal;

    let server = TestServer::start("vod-http-url-no-playback").await;
    let caller = alice(&server).await;
    let looked = AtomicBool::new(false);
    let lan = async {
        looked.store(true, Ordering::SeqCst);
        None
    };
    let answered = server
        .services
        .vod()
        .http_url(&caller, &Playbacks::new_handle().unwrap(), &NoUrls, lan)
        .await;
    assert!(
        matches!(answered, Ok(Err(HttpPlaybackRefusal::NoSuchPlayback))),
        "{answered:?}"
    );
    assert!(
        !looked.load(Ordering::SeqCst),
        "the LAN address was looked for a playback that is not there"
    );
    server.stop().await;
}
