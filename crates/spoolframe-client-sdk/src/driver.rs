//! Drives the app's player through a playback's life: the SDK keeps
//! where it is (open, restarting for a seek, failed), the app's
//! [`PlaybackDriver`] only does what it is told.
//!
//! A converted stream cannot seek: each seek restarts the encode there,
//! and the player is given a new reader from its start. Seeks while
//! scrubbing (within [`SEEK_GATHER`]) gather into one restart, and a
//! paused player stays paused. A re-plan, or a playback the SDK started
//! again after the server ended it, gets a new reader at the same place.
//! A direct play resumed before its length is known prerolls paused and
//! seeks once it is.
//!
//! Given a [`MarkerTracker`], the controller follows the item's markers
//! too: the app feeds it positions ([`PlaybackController::on_position`])
//! and gets back what to show, and an intro skipped by itself is sought
//! by the controller, only where a seek has landed.
//!
//! While a seek is in flight the player still says where it was: the
//! markers and the progress ([`PlaybackController::set_state`]) go by the
//! seek's target instead, until a new position lands within
//! [`SEEK_LANDED`] of it or the app says it is done
//! ([`PlaybackController::seek_done`]). A seek that never lands there (cut
//! short at the file's end, snapped to a keyframe further off, refused)
//! counts no more once the player has played on [`SEEK_LANDED`] from
//! where it did land, or after [`SEEK_GIVE_UP`].
//! The controller's own seeks count; one the player makes by itself (its
//! own scrubber) is told with [`PlaybackController::seek_started`]. The
//! gate is the playback's ([`ManagedPlayback::seek_started`]), so an app
//! with no controller (the FFI's) reports through the same one.
//!
//! Everything here stays on the app's thread: the driver need not be
//! `Send`, and the app gives a [`LocalSpawn`] for the controller's own
//! work, as the media reader takes its `Spawn`.
//! Timers run on the playback's runtime, so any executor can wait on
//! them.

use crate::managed::seek_gate::SeekGate;
use crate::markers::{MarkerAction, MarkerTracker};
use crate::{ManagedPlayback, Playback, PlayerState, SdkError};
use futures_util::future::LocalBoxFuture;
use parking_lot::Mutex;
use spoolframe_protocol::PlaybackPlan;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;
use tokio::sync::watch;

/// How long seeks gather into one restart of a converted stream.
pub const SEEK_GATHER: Duration = Duration::from_millis(250);

pub use crate::managed::seek_gate::{SEEK_GIVE_UP, SEEK_LANDED};

/// Runs a future on the app's own thread (a GTK main loop's
/// `spawn_future_local`, a `LocalSet`).
pub type LocalSpawn = Rc<dyn Fn(LocalBoxFuture<'static, ()>)>;

/// The app's player, as the SDK drives it.
pub trait PlaybackDriver {
    /// Play `playback` with a new reader made from it, from its start.
    /// `resume`: where to seek once the length is known (direct play;
    /// a converted encode begins where it was asked).
    fn load(&self, playback: Playback, resume: Option<Duration>);
    fn play(&self);
    fn pause(&self);
    /// A seek in the file (direct play).
    fn seek(&self, to: Duration);
    /// Stop the player, done once it reads no more of its reader.
    fn stop_and_wait(&self) -> LocalBoxFuture<'static, ()>;
    /// The playback failed: say so.
    fn failed(&self, error: SdkError);
}

/// Where the playback is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// The player has a reader. `resume`: where to seek once the length
    /// is known.
    Open {
        resume: Option<Duration>,
    },
    /// A converted restart: the server is asked, once `sent`, for a new
    /// encode at `to`. Seeks while scrubbing gather into the one not yet
    /// sent.
    Restarting {
        to: Duration,
        sent: bool,
    },
    Failed,
}

/// Owns the stages of a playback the app's player plays
/// ([`PlaybackDriver`]). One per item; drop it to let go.
///
/// Dropping it drops its futures on the [`LocalSpawn`] there and then,
/// on the thread that drops it: the one that follows the playback's
/// changes, and a restart under way. A restart waiting on the server is
/// given up, and the player gets nothing more from this controller. The
/// executor finds them done the next time it polls them.
///
/// For an app on GLib (GTK), or any executor that must not be woken from
/// another thread once it is gone: drop the controller on the app's
/// thread before the playback ends ([`crate::PlayerSession::end`]). Its
/// futures wait on the playback's watch channel with the app's waker,
/// and the playback can be dropped on a Tokio thread, which would wake
/// them from there. A GLib task woken that way after its `MainContext`
/// is gone is finalized off its thread, and the app aborts ("Value
/// dropped on a different thread").
///
/// The futures are not given the app's waker itself, but one that
/// forwards to it until the drop. Until then the playback's runtime wakes
/// the app's executor from its threads, as with any future that waits on
/// Tokio. Once the drop has returned, no other thread wakes or drops the
/// app's waker, even one that took the forwarding waker just before (the
/// watch channel sending a change, a runtime task completing): its wake
/// is lost, and only the forwarding waker, which holds nothing of the
/// app's, can still be dropped there. Futures of the app's own that wait
/// on the playback are the app's to end the same way.
pub struct PlaybackController(Rc<Controller>);

impl Drop for PlaybackController {
    fn drop(&mut self) {
        self.0.tasks.close();
    }
}

struct Controller {
    playback: ManagedPlayback,
    driver: Rc<dyn PlaybackDriver>,
    tasks: LocalTasks,
    stage: Cell<Stage>,
    /// One more for each restart begun: a slow one does not replace a
    /// newer.
    restarts: Cell<u64>,
    /// The viewer paused (or never played): a new reader stays paused.
    held: Cell<bool>,
    /// The playback's generation the player's reader is of
    /// ([`ManagedPlayback::generation`]).
    loaded: Cell<u64>,
    core: Core,
}

/// What a played item shares, from a server or a file on this device
/// ([`PlaybackController`], [`LocalController`]): its markers and its
/// length. Where the player is comes through a seek gate: the playback's
/// ([`ManagedPlayback::seek_started`]), or a local file's own.
#[derive(Default)]
struct Core {
    /// The item's length, once the player knows it.
    length: Cell<Option<Duration>>,
    markers: RefCell<Option<MarkerTracker>>,
}

impl Core {
    /// The player is at `at` (through the gate), `settled` or not: what to
    /// show of the markers. An intro skipped by itself is sought with
    /// `seek`, only where settled.
    fn on_position(
        &self,
        at: Duration,
        settled: bool,
        seek: impl Fn(Duration),
    ) -> Vec<MarkerAction> {
        let actions = match self.markers.borrow_mut().as_mut() {
            Some(tracker) => tracker.on_position(at, self.length.get(), settled),
            None => Vec::new(),
        };
        for action in &actions {
            if let MarkerAction::AutoSkip { to } = action {
                seek(*to);
            }
        }
        actions
    }

    /// Undo the intro skipped by itself in the last few seconds: back
    /// where it was, with `seek`. Where that is, or `None` when there is
    /// none to undo.
    fn undo_skip(&self, seek: impl Fn(Duration)) -> Option<Duration> {
        let back = self.markers.borrow_mut().as_mut().and_then(|t| t.undo());
        back.inspect(|at| seek(*at))
    }

    /// Whether the intro skipped by itself can still be undone.
    fn undoable(&self) -> bool {
        self.markers
            .borrow()
            .as_ref()
            .is_some_and(MarkerTracker::undoable)
    }

    fn set_has_next(&self, has_next: bool) {
        if let Some(tracker) = self.markers.borrow_mut().as_mut() {
            tracker.markers_mut().set_has_next(has_next);
        }
    }

    fn set_auto_skip(&self, auto_skip: bool) {
        if let Some(tracker) = self.markers.borrow_mut().as_mut() {
            tracker.set_auto_skip(auto_skip);
        }
    }
}

fn converted(plan: &PlaybackPlan) -> bool {
    matches!(plan, PlaybackPlan::Converted { .. })
}

impl PlaybackController {
    /// Give the player `playback`. `resume`: where the viewer was; a
    /// direct play prerolls paused and seeks there once its length is
    /// known ([`Self::length_known`]). `autoplay`: play once ready, else
    /// wait paused for [`Self::play`].
    pub fn new(
        playback: ManagedPlayback,
        driver: Rc<dyn PlaybackDriver>,
        spawn: LocalSpawn,
        resume: Option<Duration>,
        autoplay: bool,
    ) -> Self {
        // Listening before the snapshot: a re-plan after it, while the app
        // loads, is a change this receiver has yet to see. One listened to
        // after would count it seen, and the player keep the old reader.
        let changes = playback.changes();
        let (p, loaded) = playback.snapshot_with_generation();
        let resume = resume.filter(|_| !converted(&p.plan));
        let this = Rc::new(Controller {
            playback,
            driver,
            tasks: LocalTasks::new(spawn),
            stage: Cell::new(Stage::Open { resume }),
            restarts: Cell::new(0),
            held: Cell::new(!autoplay),
            loaded: Cell::new(loaded),
            core: Core::default(),
        });
        // Until the player is there, what it says (a paused tick at 0
        // before the length is known) is the resume's position, not 0.
        if let Some(at) = resume {
            this.playback.seek_started(at);
        }
        this.driver.load(p, resume);
        if resume.is_some() || !autoplay {
            this.driver.pause();
        } else {
            this.driver.play();
        }
        follow_changes(&this, changes);
        Self(this)
    }

    pub fn play(&self) {
        self.0.held.set(false);
        self.0.driver.play();
    }

    pub fn pause(&self) {
        self.0.held.set(true);
        self.0.driver.pause();
    }

    /// The player knows the length now, `length`: a direct play waiting
    /// to resume seeks there, and plays unless paused.
    pub fn length_known(&self, length: Duration) {
        self.0.core.length.set(Some(length));
        let Stage::Open { resume: Some(at) } = self.0.stage.get() else {
            return;
        };
        self.0.stage.set(Stage::Open { resume: None });
        self.0.playback.seek_started(at);
        self.0.driver.seek(at);
        if !self.0.held.get() {
            self.0.driver.play();
        }
    }

    /// Follow the item's markers with `tracker` (made from the
    /// playback's `markers`).
    pub fn with_markers(self, tracker: MarkerTracker) -> Self {
        *self.0.core.markers.borrow_mut() = Some(tracker);
        self
    }

    /// The player is at `at`: what to show of the markers, each only when
    /// it changes. An intro skipped by itself is sought here, and only
    /// where the playback has settled (no restart under way, no resume
    /// waiting for the length). Nothing without markers.
    pub fn on_position(&self, at: Duration) -> Vec<MarkerAction> {
        let (at, settled) = self.0.position(at);
        self.0.core.on_position(at, settled, |to| self.0.seek(to))
    }

    /// Whether the intro skipped by itself can still be undone
    /// ([`Self::undo_skip`]): for a view that comes after the skip, and has
    /// missed its [`MarkerAction::AutoSkip`], to show Undo or not.
    pub fn undoable(&self) -> bool {
        self.0.stage.get() != Stage::Failed && self.0.core.undoable()
    }

    /// Undo the intro skipped by itself in the last few seconds: back
    /// where it was. Where that is, for a scrubber that cannot wait for a
    /// converted stream's new encode; `None` when there is none to undo.
    pub fn undo_skip(&self) -> Option<Duration> {
        // A failed playback seeks no more: no target to promise.
        if self.0.stage.get() == Stage::Failed {
            return None;
        }
        self.0.core.undo_skip(|at| self.0.seek(at))
    }

    /// Where the player is for the app's own progress (a scrubber), the
    /// player at `at`: a seek's target while the seek is in flight, a
    /// converted restart's until the new encode plays. As
    /// [`LocalController::position`].
    pub fn position(&self, at: Duration) -> Duration {
        self.0.position(at).0
    }

    /// Whether something follows the item: the credits' button is Next.
    pub fn set_has_next(&self, has_next: bool) {
        self.0.core.set_has_next(has_next);
    }

    /// Skip intros by themselves, or not.
    pub fn set_auto_skip(&self, auto_skip: bool) {
        self.0.core.set_auto_skip(auto_skip);
    }

    /// Seek to `to`. In a direct play, the player seeks; a converted
    /// stream restarts its encode there, seeks within [`SEEK_GATHER`]
    /// gathered into one restart.
    pub fn seek_coalesced(&self, to: Duration) {
        self.0.seek(to);
    }

    /// The player is in `state`: reported as the playback's progress
    /// ([`ManagedPlayback::set_state`]), at a seek's target while the seek
    /// is in flight.
    pub fn set_state(&self, state: PlayerState) -> Result<(), SdkError> {
        self.0.playback.set_state(state)
    }

    /// The player seeks to `target` by itself (its own scrubber): as
    /// [`ManagedPlayback::seek_started`].
    pub fn seek_started(&self, target: Duration) {
        self.0.playback.seek_started(target);
    }

    /// The player says its seek is done: its positions count again.
    pub fn seek_done(&self) {
        self.0.playback.seek_done();
    }

    /// Whether a converted restart is under way: the player's positions
    /// are the old encode's until it is done.
    pub fn restarting(&self) -> bool {
        matches!(self.0.stage.get(), Stage::Restarting { .. })
    }
}

/// The controller of a file on this device (a download played offline):
/// the markers, the length and the seek gate of a [`PlaybackController`],
/// with no server to restart or report to. The app's player plays the file
/// itself; `seek` is how the controller moves it (an intro skipped by
/// itself, an undo).
pub struct LocalController {
    core: Core,
    /// Its own seek gate: there is no playback to hold one.
    gate: RefCell<SeekGate>,
    seek: Box<dyn Fn(Duration)>,
}

impl LocalController {
    pub fn new(seek: impl Fn(Duration) + 'static) -> Self {
        Self {
            core: Core::default(),
            gate: RefCell::default(),
            seek: Box::new(seek),
        }
    }

    /// Follow the item's markers with `tracker`.
    pub fn with_markers(self, tracker: MarkerTracker) -> Self {
        *self.core.markers.borrow_mut() = Some(tracker);
        self
    }

    /// The player knows the length now: intros are skipped by themselves
    /// from here.
    pub fn length_known(&self, length: Duration) {
        self.core.length.set(Some(length));
    }

    /// The player is at `at`: as [`PlaybackController::on_position`].
    pub fn on_position(&self, at: Duration) -> Vec<MarkerAction> {
        let (at, settled) = self.gate.borrow_mut().position(at);
        self.core.on_position(at, settled, |to| self.seek_to(to))
    }

    /// Where the player is for the app's own progress: a seek's target
    /// while the seek is in flight.
    pub fn position(&self, at: Duration) -> Duration {
        self.gate.borrow_mut().position(at).0
    }

    /// Seek the player to `to`, a seek in flight until it lands.
    pub fn seek_to(&self, to: Duration) {
        self.gate.borrow_mut().started(to);
        (self.seek)(to);
    }

    /// As [`PlaybackController::seek_started`].
    pub fn seek_started(&self, target: Duration) {
        self.gate.borrow_mut().started(target);
    }

    /// As [`PlaybackController::seek_done`].
    pub fn seek_done(&self) {
        self.gate.borrow_mut().done();
    }

    /// As [`PlaybackController::undoable`].
    pub fn undoable(&self) -> bool {
        self.core.undoable()
    }

    /// As [`PlaybackController::undo_skip`].
    pub fn undo_skip(&self) -> Option<Duration> {
        self.core.undo_skip(|at| self.seek_to(at))
    }

    pub fn set_has_next(&self, has_next: bool) {
        self.core.set_has_next(has_next);
    }

    pub fn set_auto_skip(&self, auto_skip: bool) {
        self.core.set_auto_skip(auto_skip);
    }
}

impl Controller {
    /// Where the playback is for the markers and the progress, the player
    /// at `at`, and whether that is settled: a converted restart's or an
    /// unlanded seek's target is not.
    fn position(&self, at: Duration) -> (Duration, bool) {
        match self.stage.get() {
            Stage::Restarting { to, .. } => (to, false),
            Stage::Failed => (at, false),
            Stage::Open { resume } => {
                let (at, landed) = self.playback.gated(at);
                (at, landed && resume.is_none())
            }
        }
    }

    fn seek(self: &Rc<Self>, to: Duration) {
        let stage = self.stage.get();
        match stage {
            Stage::Restarting { sent: false, .. } => {
                self.stage.set(Stage::Restarting { to, sent: false });
            }
            Stage::Restarting { .. } | Stage::Open { .. } if self.playback.is_converted() => {
                self.stage.set(Stage::Restarting { to, sent: false });
                let restart = self.restarts.get() + 1;
                self.restarts.set(restart);
                let weak = Rc::downgrade(self);
                let playback = self.playback.clone();
                self.tasks.spawn(Box::pin(async move {
                    playback.delay(SEEK_GATHER).await;
                    if let Some(this) = weak.upgrade() {
                        this.send_restart(restart).await;
                    }
                }));
            }
            Stage::Open { .. } => {
                self.stage.set(Stage::Open { resume: None });
                self.playback.seek_started(to);
                self.driver.seek(to);
            }
            Stage::Restarting { .. } | Stage::Failed => {}
        }
    }

    /// The app dropped the [`PlaybackController`], maybe from inside a
    /// call to the driver this future made: it asks nothing more of the
    /// player or the server.
    fn dropped(&self) -> bool {
        self.tasks.closed.get()
    }

    /// The gathered restart goes to the server; its answer plays, as the
    /// viewer left it.
    async fn send_restart(self: Rc<Self>, restart: u64) {
        if self.restarts.get() != restart {
            return;
        }
        let Stage::Restarting { to, sent: false } = self.stage.get() else {
            return;
        };
        self.stage.set(Stage::Restarting { to, sent: true });
        // A newer restart replaces this one.
        let overtaken = || {
            self.restarts.get() != restart
                || self.stage.get() != (Stage::Restarting { to, sent: true })
        };
        self.driver.stop_and_wait().await;
        // Let go of while the player stopped: no seek for nobody.
        if self.dropped() {
            return;
        }
        // A newer restart begun while the player stopped may have had its
        // encode already: this seek would replace it on the server.
        if overtaken() {
            return;
        }
        let answer = self.playback.seek(to).await;
        if overtaken() {
            return;
        }
        match answer {
            // The playback as it is now, which a re-plan since the answer
            // may have moved on.
            Ok(_) => {
                let (next, generation) = self.playback.snapshot_with_generation();
                self.load(next, generation, None);
            }
            Err(error) => {
                self.stage.set(Stage::Failed);
                self.driver.failed(error);
            }
        }
    }

    /// The player gets a new reader of `next`, of `generation`, paused or
    /// playing as the viewer left it. The two are read together
    /// ([`ManagedPlayback::snapshot_with_generation`]): a generation read
    /// apart could be a newer re-plan's, and that re-plan then skipped.
    fn load(&self, next: Playback, generation: u64, resume: Option<Duration>) {
        self.loaded.set(generation);
        self.playback.seek_done();
        self.stage.set(Stage::Open { resume });
        self.driver.load(next, resume);
        // Let go of in the load: the player is the app's again.
        if self.dropped() {
            return;
        }
        if self.held.get() || resume.is_some() {
            self.driver.pause();
        } else {
            self.driver.play();
        }
    }
}

/// The controller's futures, on the app's [`LocalSpawn`]. Each is held
/// here, the executor gets a shell that polls it: [`Self::close`] drops
/// them all on its caller's thread. Waiting on until the playback's watch
/// channel woke them, they could be woken, and the last of the app's
/// waker dropped, on a Tokio thread.
///
/// They are polled with a [`Forward`], not the app's waker: what they
/// waited on (the watch channel, a runtime task's `JoinHandle`) can hold
/// on to, and use, the waker it was given after they are dropped: the
/// channel takes it off its list to wake it outside its lock, the task
/// wakes and drops its join waker as it completes. The close takes the
/// app's waker out of the forward, so none of that reaches it.
struct LocalTasks {
    spawn: LocalSpawn,
    closed: Cell<bool>,
    /// Those not done; the shells own them.
    held: RefCell<Vec<Weak<LocalTask>>>,
}

struct LocalTask {
    future: RefCell<Option<LocalBoxFuture<'static, ()>>>,
    closed: Cell<bool>,
    /// Forwards to the shell's waker until closed or done.
    forward: Arc<Forward>,
    /// `forward` as a waker, for polling the future.
    waker: Waker,
}

/// Wakes the app's executor until revoked. Woken from any thread; the
/// app's waker is used, and dropped, only under the lock, so once
/// [`Self::revoke`] returns, no other thread can touch it.
#[derive(Default)]
struct Forward(Mutex<Option<Waker>>);

impl Forward {
    fn set(&self, waker: &Waker) {
        let mut app = self.0.lock();
        if !app.as_ref().is_some_and(|w| w.will_wake(waker)) {
            *app = Some(waker.clone());
        }
    }

    /// The app's waker, out of the forward: what wakes it from here on is
    /// lost. Waits for a wake in flight on another thread.
    fn revoke(&self) -> Option<Waker> {
        self.0.lock().take()
    }
}

impl std::task::Wake for Forward {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        // Under the lock: a revoke waits until it is done.
        if let Some(app) = self.0.lock().as_ref() {
            app.wake_by_ref();
        }
    }
}

impl Drop for LocalTask {
    /// The executor drops the shell, done or unfinished (its loop gone),
    /// and the app's waker here, on its own thread, not with the last
    /// forward wherever that goes.
    fn drop(&mut self) {
        drop(self.forward.revoke());
    }
}

impl LocalTasks {
    fn new(spawn: LocalSpawn) -> Self {
        Self {
            spawn,
            closed: Cell::new(false),
            held: RefCell::default(),
        }
    }

    /// Run `future` on the app's executor, until it is done or closed. Once
    /// closed, it is dropped unrun.
    fn spawn(&self, future: LocalBoxFuture<'static, ()>) {
        if self.closed.get() {
            return;
        }
        let forward = Arc::new(Forward::default());
        let task = Rc::new(LocalTask {
            future: RefCell::new(Some(future)),
            closed: Cell::new(false),
            waker: forward.clone().into(),
            forward,
        });
        {
            let mut held = self.held.borrow_mut();
            held.retain(|t| t.strong_count() > 0);
            held.push(Rc::downgrade(&task));
        }
        (self.spawn)(Box::pin(std::future::poll_fn(move |cx| task.poll(cx))));
    }

    /// Drop every future now, and those spawned from here on.
    fn close(&self) {
        self.closed.set(true);
        // Out of the cell first: dropping a future may drop what spawns.
        for task in self.held.take().iter().filter_map(Weak::upgrade) {
            task.close();
        }
    }
}

impl LocalTask {
    fn poll(&self, cx: &mut Context<'_>) -> Poll<()> {
        if !self.closed.get() {
            self.forward.set(cx.waker());
            let pending = self.future.borrow_mut().as_mut().is_some_and(|future| {
                future
                    .as_mut()
                    .poll(&mut Context::from_waker(&self.waker))
                    .is_pending()
            });
            // Closed while it was polled: its close could not drop it.
            if pending && !self.closed.get() {
                return Poll::Pending;
            }
        }
        // Out of the cell first: dropping it may drop the controller, and
        // close this task. The app's waker goes with the shell, on this
        // thread ([`Drop`]).
        drop(self.future.take());
        Poll::Ready(())
    }

    fn close(&self) {
        self.closed.set(true);
        // First, so that nothing the future gave its waker to reaches the
        // app's from here on, even while the future is being polled.
        let app = self.forward.revoke();
        // Being polled (the controller dropped from inside it): the poll
        // drops it once it returns, and its executor polls it no more.
        let future = match self.future.try_borrow_mut() {
            Ok(mut future) => future.take(),
            Err(_) => return,
        };
        drop(future);
        // The shell, to finish, on this thread.
        if let Some(app) = app {
            app.wake();
        }
    }
}

/// A re-plan, or a playback started again behind the app, gets a new
/// reader where the viewer is; a restart under way makes its own.
fn follow_changes(this: &Rc<Controller>, mut changes: watch::Receiver<Playback>) {
    let weak: Weak<Controller> = Rc::downgrade(this);
    this.tasks.spawn(Box::pin(async move {
        while changes.changed().await.is_ok() {
            changes.borrow_and_update();
            let Some(this) = weak.upgrade() else { return };
            if !matches!(this.stage.get(), Stage::Open { .. }) {
                continue;
            }
            // The same bytes at every offset: the reader reads on. The
            // atomic first, to not copy the playback for nothing.
            if this.loaded.get() == this.playback.generation() {
                continue;
            }
            let (next, generation) = this.playback.snapshot_with_generation();
            if this.loaded.get() == generation {
                continue;
            }
            let at = this.playback.last_position();
            // A converted encode begins where it was started.
            let resume = at.filter(|_| !converted(&next.plan));
            this.load(next, generation, resume);
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Chunk, PlaybackBackend, PlaybackChange, PlaybackOptions};
    use async_trait::async_trait;
    use parking_lot::Mutex;
    use spoolframe_protocol::{BitmapSubtitles, PlaybackHandle, Selection};
    use spoolframe_types::{Container, Delivery, MediaId, MediaKind, Namespace};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};

    /// A server whose seeks each make a new encode.
    #[derive(Default)]
    struct Server {
        converted: AtomicBool,
        expired: AtomicBool,
        epoch: AtomicU32,
        seeks: Mutex<Vec<u64>>,
        starts: AtomicU32,
        /// Each seek takes this long on the link.
        seek_takes: Mutex<Duration>,
        /// Seeks are refused.
        seek_refused: AtomicBool,
    }

    #[async_trait]
    impl PlaybackBackend for Server {
        async fn start(
            &self,
            _: &MediaId,
            _: Option<Selection>,
            _: PlaybackOptions,
        ) -> Result<Playback, SdkError> {
            let n = self.starts.fetch_add(1, SeqCst) + 1;
            let plan = if self.converted.load(SeqCst) {
                PlaybackPlan::Converted {
                    delivery: Delivery::Progressive,
                    container: Container::Matroska,
                    video: None,
                    audio: None,
                    subtitle: None,
                    ladder: Vec::new(),
                    reasons: Vec::new(),
                    source_codec: None,
                }
            } else {
                PlaybackPlan::Direct {
                    container: Container::Matroska,
                    video: None,
                    audio: None,
                    subtitle: None,
                    source_codec: None,
                }
            };
            Ok(Playback {
                handle: PlaybackHandle::from(n.to_string()),
                plan,
                size: 100,
                chosen: None,
                epoch: 0,
                markers: Vec::new(),
                duration: None,
                wan: None,
                seen_path: None,
            })
        }
        async fn read(&self, h: &PlaybackHandle, _: u64, _: u64) -> Result<Vec<u8>, SdkError> {
            if h.as_str() == "1" && self.expired.load(SeqCst) {
                return Err(SdkError::PlaybackExpired);
            }
            Ok(vec![1])
        }
        async fn read_chunk(
            &self,
            _: &PlaybackHandle,
            e: u32,
            _: u64,
            _: u64,
        ) -> Result<Chunk, SdkError> {
            Ok(Chunk {
                bytes: vec![1],
                size: 1,
                complete: true,
                epoch: e,
            })
        }
        async fn seek(&self, _: &PlaybackHandle, at: Duration) -> Result<u32, SdkError> {
            self.seeks.lock().push(at.as_secs());
            let takes = *self.seek_takes.lock();
            tokio::time::sleep(takes).await;
            if self.seek_refused.load(SeqCst) {
                return Err(SdkError::InvalidInput("no seeking here".into()));
            }
            Ok(self.epoch.fetch_add(1, SeqCst) + 1)
        }
        /// A new encode with the subtitle, as a converted playback's.
        async fn subtitle(
            &self,
            _: &PlaybackHandle,
            _: Option<u32>,
            _: &crate::Replan,
        ) -> Result<PlaybackChange, SdkError> {
            let p = self
                .start(
                    &MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap(),
                    None,
                    PlaybackOptions::default(),
                )
                .await?;
            Ok(PlaybackChange {
                plan: p.plan,
                size: p.size,
                epoch: self.epoch.fetch_add(1, SeqCst) + 1,
                wan: None,
                seen_path: None,
            })
        }
        async fn progress(&self, _: &PlaybackHandle, _: Duration) -> Result<(), SdkError> {
            Ok(())
        }
        async fn stop(&self, _: &PlaybackHandle) -> Result<(), SdkError> {
            Ok(())
        }
        fn link_meter(&self) -> Option<std::sync::Arc<crate::LinkMeter>> {
            None
        }
        fn shares(
            &self,
        ) -> Option<tokio::sync::broadcast::Receiver<crate::managed::PlaybackShare>> {
            None
        }
        async fn set_track_override(
            &self,
            _: &spoolframe_types::MediaId,
            _: spoolframe_protocol::Selection,
        ) -> Result<(), crate::SdkError> {
            Err(crate::SdkError::InvalidInput(
                "no track choices here".into(),
            ))
        }
        async fn read_subtitle(
            &self,
            _: &spoolframe_protocol::PlaybackHandle,
        ) -> Result<crate::Subtitle, crate::SdkError> {
            Err(crate::SdkError::InvalidInput(
                "no subtitle files here".into(),
            ))
        }
        fn subtitle_timings(
            &self,
        ) -> Option<(
            spoolframe_protocol::EndpointKey,
            tokio::sync::broadcast::Receiver<crate::SubtitleTimingEvent>,
        )> {
            None
        }
        fn route(&self) -> Option<crate::RemoteMode> {
            None
        }
    }

    /// What the player was told, and how long each stop takes, in turn
    /// (none: at once).
    #[derive(Default)]
    struct Player(RefCell<Vec<String>>, RefCell<Vec<Duration>>);

    impl PlaybackDriver for Player {
        fn load(&self, p: Playback, resume: Option<Duration>) {
            let resume = resume.map(|r| r.as_secs());
            self.0
                .borrow_mut()
                .push(format!("load:{}:{}:{resume:?}", p.handle.as_str(), p.epoch));
        }
        fn play(&self) {
            self.0.borrow_mut().push("play".into());
        }
        fn pause(&self) {
            self.0.borrow_mut().push("pause".into());
        }
        fn seek(&self, to: Duration) {
            self.0.borrow_mut().push(format!("seek:{}", to.as_secs()));
        }
        fn stop_and_wait(&self) -> LocalBoxFuture<'static, ()> {
            self.0.borrow_mut().push("stop".into());
            let mut takes = self.1.borrow_mut();
            let takes = (!takes.is_empty()).then(|| takes.remove(0));
            Box::pin(async move {
                if let Some(takes) = takes {
                    tokio::time::sleep(takes).await;
                }
            })
        }
        fn failed(&self, error: SdkError) {
            self.0.borrow_mut().push(format!("failed:{error}"));
        }
    }

    fn local() -> LocalSpawn {
        Rc::new(|future| {
            tokio::task::spawn_local(future);
        })
    }

    /// As [`local`], keeping what it spawns, for [`all_end`].
    fn local_kept() -> (LocalSpawn, Rc<RefCell<Vec<tokio::task::JoinHandle<()>>>>) {
        let tasks = Rc::new(RefCell::new(Vec::new()));
        let spawn: LocalSpawn = {
            let tasks = tasks.clone();
            Rc::new(move |future| tasks.borrow_mut().push(tokio::task::spawn_local(future)))
        };
        (spawn, tasks)
    }

    /// A Tokio runtime off this thread, which a [`PlainLoop`] here is not
    /// part of.
    fn one_worker() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
    }

    async fn start(server: &Arc<Server>) -> ManagedPlayback {
        let item = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        ManagedPlayback::open(server.clone(), item, None, PlaybackOptions::default())
            .await
            .unwrap()
    }

    fn took(player: &Player) -> Vec<String> {
        std::mem::take(&mut *player.0.borrow_mut())
    }

    /// A main loop with no Tokio runtime, as GTK's: what it is given is
    /// polled on this thread, all with the one waker.
    struct PlainLoop {
        queue: Rc<RefCell<Vec<LocalBoxFuture<'static, ()>>>>,
        waker: std::task::Waker,
        unpark: Arc<Unpark>,
    }

    /// Wakes the loop's thread, and counts the wakes from any other: a
    /// GLib task woken from there once its context is gone aborts the
    /// app.
    struct Unpark {
        thread: std::thread::Thread,
        foreign: AtomicU32,
    }

    impl std::task::Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            if std::thread::current().id() != self.thread.id() {
                self.foreign.fetch_add(1, SeqCst);
            }
            self.thread.unpark();
        }
    }

    impl Default for PlainLoop {
        fn default() -> Self {
            let unpark = Arc::new(Unpark {
                thread: std::thread::current(),
                foreign: AtomicU32::new(0),
            });
            Self {
                queue: Rc::default(),
                waker: unpark.clone().into(),
                unpark,
            }
        }
    }

    impl PlainLoop {
        fn spawn(&self) -> LocalSpawn {
            let queue = self.queue.clone();
            Rc::new(move |future| queue.borrow_mut().push(future))
        }

        /// Poll each future it has once.
        fn turn(&self) {
            let mut cx = std::task::Context::from_waker(&self.waker);
            let mut polled = self.queue.take();
            polled.retain_mut(|future| future.as_mut().poll(&mut cx).is_pending());
            self.queue.borrow_mut().append(&mut polled);
        }

        /// Poll what it has until `done`.
        fn run_until(&self, done: impl Fn() -> bool) {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !done() {
                assert!(std::time::Instant::now() < deadline, "never done");
                self.turn();
                std::thread::park_timeout(Duration::from_millis(10));
            }
        }

        fn is_empty(&self) -> bool {
            self.queue.borrow().is_empty()
        }

        /// How many times a thread other than the loop's woke it.
        fn foreign_wakes(&self) -> u32 {
            self.unpark.foreign.load(SeqCst)
        }
    }

    /// A GTK app drops its controller on its main thread, then ends the
    /// playback on Tokio, where the last `ManagedPlayback` (and its watch
    /// channel's sender) goes. The controller's futures waited on that
    /// channel with the main loop's waker, so its drop woke them from a
    /// Tokio thread, and GLib, its context gone, aborted. Now they are
    /// dropped with the controller, on its thread: nothing of the app's
    /// is woken from Tokio, and the loop has nothing left to poll.
    #[test]
    fn a_dropped_controller_s_futures_end_on_its_thread() {
        let runtime = one_worker();
        let server = Arc::new(Server::default());
        let playback = runtime.block_on(start(&server));
        let main_loop = PlainLoop::default();
        let player = Rc::new(Player::default());
        let c = PlaybackController::new(
            playback.clone(),
            player.clone(),
            main_loop.spawn(),
            None,
            true,
        );
        // The controller now waits on the playback's changes.
        main_loop.turn();
        assert!(!main_loop.is_empty());
        drop(c);
        runtime
            .block_on(runtime.spawn(async move { drop(playback) }))
            .unwrap();
        assert_eq!(main_loop.foreign_wakes(), 0);
        main_loop.turn();
        assert!(main_loop.is_empty());
    }

    /// A waker a future gave away before it was closed (one Tokio's watch
    /// channel took off its list to wake, a `JoinHandle`'s) and used on
    /// another thread after the close no longer reaches the app's: the
    /// futures are polled with one that forwards to it until the close.
    #[test]
    fn a_waker_used_after_the_close_does_not_reach_the_app() {
        let main_loop = PlainLoop::default();
        let tasks = LocalTasks::new(main_loop.spawn());
        let kept: Arc<Mutex<Option<Waker>>> = Arc::default();
        tasks.spawn(Box::pin({
            let kept = kept.clone();
            std::future::poll_fn(move |cx| {
                *kept.lock() = Some(cx.waker().clone());
                Poll::<()>::Pending
            })
        }));
        main_loop.turn();
        let waker = kept.lock().take().unwrap();
        tasks.close();
        std::thread::spawn(move || {
            waker.wake_by_ref();
            drop(waker);
        })
        .join()
        .unwrap();
        assert_eq!(main_loop.foreign_wakes(), 0);
        main_loop.turn();
        assert!(main_loop.is_empty());
    }

    /// Each of `tasks` ends, and not by a panic, within a few
    /// milliseconds of (paused) time.
    async fn all_end(tasks: &RefCell<Vec<tokio::task::JoinHandle<()>>>) {
        let tasks = tasks.take();
        let ended = async {
            for task in tasks {
                task.await.unwrap();
            }
        };
        tokio::time::timeout(Duration::from_millis(10), ended)
            .await
            .expect("the controller's futures outlive it");
    }

    /// A restart waiting on the server, dropped with its controller, ends
    /// there: it loads nothing later, and its future and the one that
    /// follows the playback's changes are done, though the playback lives
    /// on.
    #[tokio::test(start_paused = true)]
    async fn a_dropped_controller_s_restart_ends_with_it() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server = Arc::new(Server::default());
                server.converted.store(true, SeqCst);
                *server.seek_takes.lock() = Duration::from_secs(60);
                let (spawn, tasks) = local_kept();
                let player = Rc::new(Player::default());
                let playback = start(&server).await;
                let c =
                    PlaybackController::new(playback.clone(), player.clone(), spawn, None, true);
                took(&player);
                c.seek_coalesced(Duration::from_secs(100));
                // Sent at 250 ms; the server answers at 60 s.
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert_eq!(took(&player), ["stop"]);
                drop(c);
                all_end(&tasks).await;
                tokio::time::sleep(Duration::from_secs(120)).await;
                assert!(took(&player).is_empty());
                drop(playback);
            })
            .await;
    }

    /// Plays as [`Player`], and lets go of its controller from inside the
    /// call `on` names ("load", "stop", "failed"), as an app that drops
    /// it there; "dropped" goes on the record then.
    struct LetsGo {
        player: Player,
        on: &'static str,
        controller: RefCell<Option<PlaybackController>>,
    }

    impl LetsGo {
        fn on(on: &'static str) -> Rc<Self> {
            Rc::new(Self {
                player: Player::default(),
                on,
                controller: RefCell::default(),
            })
        }

        fn hold(&self, controller: PlaybackController) {
            took(&self.player);
            *self.controller.borrow_mut() = Some(controller);
        }

        fn called(&self, call: &str) {
            if call != self.on {
                return;
            }
            if let Some(controller) = self.controller.take() {
                drop(controller);
                self.player.0.borrow_mut().push("dropped".into());
            }
        }

        /// What the controller asked of the player after it was dropped,
        /// or `None` while it is held.
        fn after_the_drop(&self) -> Option<Vec<String>> {
            let calls = self.player.0.borrow();
            let at = calls.iter().position(|c| c == "dropped")?;
            Some(calls[at + 1..].to_vec())
        }
    }

    impl PlaybackDriver for LetsGo {
        fn load(&self, p: Playback, resume: Option<Duration>) {
            self.player.load(p, resume);
            self.called("load");
        }
        fn play(&self) {
            self.player.play();
            self.called("play");
        }
        fn pause(&self) {
            self.player.pause();
            self.called("pause");
        }
        fn seek(&self, to: Duration) {
            self.player.seek(to);
            self.called("seek");
        }
        fn stop_and_wait(&self) -> LocalBoxFuture<'static, ()> {
            let stopped = self.player.stop_and_wait();
            self.called("stop");
            stopped
        }
        fn failed(&self, error: SdkError) {
            self.player.failed(error);
            self.called("failed");
        }
    }

    /// An app that lets go of its controller when told the playback
    /// failed drops it from inside the controller's own restart: that
    /// restart ends once it returns, the other at once.
    #[tokio::test(start_paused = true)]
    async fn a_controller_dropped_from_its_own_restart_ends_its_futures() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server = Arc::new(Server::default());
                server.converted.store(true, SeqCst);
                server.seek_refused.store(true, SeqCst);
                let (spawn, tasks) = local_kept();
                let driver = LetsGo::on("failed");
                let playback = start(&server).await;
                let c =
                    PlaybackController::new(playback.clone(), driver.clone(), spawn, None, true);
                c.seek_coalesced(Duration::from_secs(100));
                driver.hold(c);
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert_eq!(driver.after_the_drop(), Some(vec![]));
                all_end(&tasks).await;
                drop(playback);
            })
            .await;
    }

    /// An app that lets go of its controller as the player is stopped for
    /// a restart: the restart asks the server for nothing more, and the
    /// player gets nothing after.
    #[tokio::test(start_paused = true)]
    async fn a_controller_dropped_as_its_restart_stops_the_player_sends_no_seek() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server = Arc::new(Server::default());
                server.converted.store(true, SeqCst);
                let driver = LetsGo::on("stop");
                let playback = start(&server).await;
                let c =
                    PlaybackController::new(playback.clone(), driver.clone(), local(), None, true);
                c.seek_coalesced(Duration::from_secs(100));
                driver.hold(c);
                tokio::time::sleep(Duration::from_secs(1)).await;
                assert_eq!(driver.after_the_drop(), Some(vec![]));
                assert!(server.seeks.lock().is_empty(), "a seek nobody waits for");
                drop(playback);
            })
            .await;
    }

    /// The gather's timer is the playback's: polled from a thread with no
    /// Tokio runtime, a converted stream's seek restarts. It panicked with
    /// "no reactor running".
    #[test]
    fn a_seek_gathers_on_a_thread_with_no_runtime() {
        let runtime = one_worker();
        let server = Arc::new(Server::default());
        server.converted.store(true, SeqCst);
        let playback = runtime.block_on(start(&server));
        assert!(tokio::runtime::Handle::try_current().is_err());
        let main_loop = PlainLoop::default();
        let player = Rc::new(Player::default());
        let c = PlaybackController::new(playback, player.clone(), main_loop.spawn(), None, true);
        took(&player);
        c.seek_coalesced(Duration::from_secs(100));
        main_loop.run_until(|| !c.restarting());
        assert_eq!(*server.seeks.lock(), [100]);
        assert_eq!(took(&player), ["stop", "load:1:1:None", "play"]);
    }

    /// A player that, while it takes its first reader, sees the playback
    /// re-planned: the app's `load` runs while the runtime goes on.
    struct ReplannedWhileLoading {
        player: Rc<Player>,
        replan: RefCell<Option<Box<dyn FnOnce()>>>,
    }

    impl PlaybackDriver for ReplannedWhileLoading {
        fn load(&self, p: Playback, resume: Option<Duration>) {
            self.player.load(p, resume);
            if let Some(replan) = self.replan.take() {
                replan();
            }
        }
        fn play(&self) {
            self.player.play();
        }
        fn pause(&self) {
            self.player.pause();
        }
        fn seek(&self, to: Duration) {
            self.player.seek(to);
        }
        fn stop_and_wait(&self) -> LocalBoxFuture<'static, ()> {
            self.player.stop_and_wait()
        }
        fn failed(&self, error: SdkError) {
            self.player.failed(error);
        }
    }

    /// A re-plan while the controller hands the player its first reader
    /// gets the player a new one: the controller follows the playback
    /// from the generation it loaded, not from when it began to listen.
    #[test]
    fn a_re_plan_while_the_first_reader_loads_is_followed() {
        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap(),
        );
        let server = Arc::new(Server::default());
        server.converted.store(true, SeqCst);
        let playback = runtime.block_on(start(&server));
        let main_loop = PlainLoop::default();
        let player = Rc::new(Player::default());
        let replan: Box<dyn FnOnce()> = Box::new({
            let (runtime, playback) = (runtime.clone(), playback.clone());
            move || {
                runtime
                    .block_on(playback.change_subtitle(
                        Some(2),
                        BitmapSubtitles::Auto,
                        Duration::ZERO,
                    ))
                    .unwrap();
            }
        });
        let driver = Rc::new(ReplannedWhileLoading {
            player: player.clone(),
            replan: RefCell::new(Some(replan)),
        });
        let _c = PlaybackController::new(playback, driver, main_loop.spawn(), None, true);
        let loads = || {
            player
                .0
                .borrow()
                .iter()
                .filter(|e| e.starts_with("load"))
                .count()
        };
        let until = std::time::Instant::now() + Duration::from_millis(300);
        main_loop.run_until(|| loads() == 2 || std::time::Instant::now() > until);
        assert_eq!(
            took(&player),
            ["load:1:0:None", "play", "load:1:1:None", "play"]
        );
    }

    /// Scrubbing a converted stream: three seeks inside 250 ms are one
    /// restart, at the last, and a paused player stays paused.
    #[tokio::test(start_paused = true)]
    async fn seeks_while_scrubbing_gather_into_one_restart() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server = Arc::new(Server::default());
                server.converted.store(true, SeqCst);
                let player = Rc::new(Player::default());
                let c = PlaybackController::new(
                    start(&server).await,
                    player.clone(),
                    local(),
                    Some(Duration::from_secs(30)),
                    true,
                );
                assert_eq!(took(&player), ["load:1:0:None", "play"]);
                c.pause();
                c.seek_coalesced(Duration::from_secs(100));
                tokio::time::sleep(Duration::from_millis(100)).await;
                c.seek_coalesced(Duration::from_secs(200));
                c.seek_coalesced(Duration::from_secs(300));
                assert!(c.restarting());
                tokio::time::sleep(Duration::from_millis(500)).await;
                assert_eq!(*server.seeks.lock(), [300]);
                assert_eq!(took(&player), ["pause", "stop", "load:1:1:None", "pause"]);
                assert!(!c.restarting());
            })
            .await;
    }

    /// A seek after the last was sent is a restart of its own; the
    /// earlier answer, overtaken, is not played.
    #[tokio::test(start_paused = true)]
    async fn a_seek_after_the_restart_was_sent_restarts_again() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server = Arc::new(Server::default());
                server.converted.store(true, SeqCst);
                let player = Rc::new(Player::default());
                let c = PlaybackController::new(
                    start(&server).await,
                    player.clone(),
                    local(),
                    None,
                    true,
                );
                took(&player);
                c.seek_coalesced(Duration::from_secs(100));
                tokio::time::sleep(Duration::from_millis(300)).await;
                c.seek_coalesced(Duration::from_secs(200));
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert_eq!(*server.seeks.lock(), [100, 200]);
                let loads: Vec<_> = took(&player)
                    .into_iter()
                    .filter(|e| e.starts_with("load"))
                    .collect();
                assert_eq!(loads.last().map(String::as_str), Some("load:1:2:None"));
            })
            .await;
    }

    /// A restart whose player is slow to stop, overtaken meanwhile by a
    /// newer one, sends no seek: it would replace the newer encode on the
    /// server, under the reader the player plays.
    #[tokio::test(start_paused = true)]
    async fn a_restart_overtaken_while_the_player_stops_sends_no_seek() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server = Arc::new(Server::default());
                server.converted.store(true, SeqCst);
                let player = Rc::new(Player::default());
                player.1.borrow_mut().push(Duration::from_secs(1));
                let c = PlaybackController::new(
                    start(&server).await,
                    player.clone(),
                    local(),
                    None,
                    true,
                );
                took(&player);
                // Sent at 250 ms; the player stops at 1250 ms.
                c.seek_coalesced(Duration::from_secs(100));
                tokio::time::sleep(Duration::from_millis(300)).await;
                // Sent at 550 ms, and done.
                c.seek_coalesced(Duration::from_secs(200));
                tokio::time::sleep(Duration::from_secs(2)).await;
                assert_eq!(*server.seeks.lock(), [200]);
            })
            .await;
    }

    /// A re-plan that lands while a restart's seek is answered is what
    /// the player gets: the restart loads the playback as it is then,
    /// not the seek's answer it overtook.
    #[tokio::test(start_paused = true)]
    async fn a_re_plan_landing_with_a_restart_s_answer_is_played() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server = Arc::new(Server::default());
                server.converted.store(true, SeqCst);
                *server.seek_takes.lock() = Duration::from_millis(100);
                let player = Rc::new(Player::default());
                let playback = start(&server).await;
                let c =
                    PlaybackController::new(playback.clone(), player.clone(), local(), None, true);
                took(&player);
                c.seek_coalesced(Duration::from_secs(100));
                // The restart is sent at 250 ms; its seek is answered at
                // 350 ms, with the subtitle change waiting behind it.
                tokio::time::sleep(Duration::from_millis(300)).await;
                tokio::task::spawn_local(async move {
                    let _ = playback
                        .change_subtitle(Some(2), BitmapSubtitles::Auto, Duration::from_secs(100))
                        .await;
                });
                tokio::time::sleep(Duration::from_millis(300)).await;
                let loads: Vec<_> = took(&player)
                    .into_iter()
                    .filter(|e| e.starts_with("load"))
                    .collect();
                assert_eq!(loads.last().map(String::as_str), Some("load:1:2:None"));
            })
            .await;
    }

    /// Resumed before the length is known, a direct play prerolls
    /// paused, then seeks and plays.
    #[tokio::test(start_paused = true)]
    async fn a_direct_resume_seeks_once_the_length_is_known() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server = Arc::new(Server::default());
                let player = Rc::new(Player::default());
                let c = PlaybackController::new(
                    start(&server).await,
                    player.clone(),
                    local(),
                    Some(Duration::from_secs(60)),
                    true,
                );
                assert_eq!(took(&player), ["load:1:0:Some(60)", "pause"]);
                c.length_known(Duration::from_secs(5400));
                assert_eq!(took(&player), ["seek:60", "play"]);
                c.length_known(Duration::from_secs(5400));
                // A direct seek goes to the player.
                c.seek_coalesced(Duration::from_secs(90));
                assert_eq!(took(&player), ["seek:90"]);
                assert!(server.seeks.lock().is_empty());
            })
            .await;
    }

    /// A paused tick at 0 while a resume waits for the length is the
    /// player not there yet: the position stays the resume's.
    #[tokio::test(start_paused = true)]
    async fn a_resume_waiting_for_the_length_keeps_its_position() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server = Arc::new(Server::default());
                let player = Rc::new(Player::default());
                let playback = start(&server).await;
                let _c = PlaybackController::new(
                    playback.clone(),
                    player.clone(),
                    local(),
                    Some(Duration::from_secs(60)),
                    true,
                );
                playback
                    .set_state(crate::PlayerState::Paused {
                        pos: Duration::ZERO,
                    })
                    .unwrap();
                assert_eq!(playback.last_position(), Some(Duration::from_secs(60)));
            })
            .await;
    }

    fn intro() -> MarkerTracker {
        use crate::markers::Markers;
        use spoolframe_types::{Marker, MarkerKind};
        let intro = Marker {
            kind: MarkerKind::Intro,
            start: std::time::Duration::from_millis(60_000),
            end: std::time::Duration::from_millis(90_000),
            to_end: false,
        };
        MarkerTracker::new(Markers::new(vec![intro], false), true)
    }

    /// The controller follows the markers: an intro is skipped by itself
    /// only once the resume has landed, and the skip can be undone.
    #[tokio::test(start_paused = true)]
    async fn an_intro_is_skipped_by_the_controller_once_settled() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server = Arc::new(Server::default());
                let player = Rc::new(Player::default());
                let c = PlaybackController::new(
                    start(&server).await,
                    player.clone(),
                    local(),
                    Some(Duration::from_secs(65)),
                    true,
                )
                .with_markers(intro());
                took(&player);
                let offered = c.on_position(Duration::from_secs(65));
                assert!(
                    !offered
                        .iter()
                        .any(|a| matches!(a, MarkerAction::AutoSkip { .. })),
                    "not while the resume waits for the length"
                );
                c.length_known(Duration::from_secs(1800));
                took(&player);
                let actions = c.on_position(Duration::from_secs(66));
                assert!(actions.contains(&MarkerAction::AutoSkip {
                    to: Duration::from_secs(90)
                }));
                assert_eq!(took(&player), ["seek:90"]);
                assert_eq!(c.undo_skip(), Some(Duration::from_secs(66)));
                assert_eq!(took(&player), ["seek:66"]);
                // Skipped once: back in the intro it is offered, not skipped.
                let again = c.on_position(Duration::from_secs(67));
                assert!(
                    !again
                        .iter()
                        .any(|a| matches!(a, MarkerAction::AutoSkip { .. }))
                );
                assert!(took(&player).is_empty());
            })
            .await;
    }

    /// While a seek is in flight the player still says where it was: the
    /// markers and the progress go by the target until it lands.
    #[tokio::test(start_paused = true)]
    async fn positions_before_a_seek_lands_count_as_its_target() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server = Arc::new(Server::default());
                let player = Rc::new(Player::default());
                let c = PlaybackController::new(
                    start(&server).await,
                    player.clone(),
                    local(),
                    None,
                    true,
                )
                .with_markers(intro());
                c.length_known(Duration::from_secs(1800));
                // The player's own scrubber, from the intro to 300 s.
                c.seek_started(Duration::from_secs(300));
                assert_eq!(c.on_position(Duration::from_secs(65)), []);
                c.set_state(PlayerState::Playing {
                    pos: Duration::from_secs(65),
                })
                .unwrap();
                assert_eq!(c.0.playback.last_position(), Some(Duration::from_secs(300)));
                // Landed: positions count again, and back in the intro it
                // is skipped.
                assert_eq!(c.on_position(Duration::from_secs(301)), []);
                c.seek_coalesced(Duration::from_secs(65));
                assert!(
                    c.on_position(Duration::from_secs(65))
                        .contains(&MarkerAction::AutoSkip {
                            to: Duration::from_secs(90)
                        })
                );
                // Told it is done, an unlanded seek counts no more.
                c.seek_started(Duration::from_secs(600));
                c.seek_done();
                assert_eq!(
                    c.on_position(Duration::from_secs(70)),
                    [MarkerAction::Offer(Some(crate::MarkerOffer::SkipIntro {
                        to: Duration::from_secs(90)
                    }))]
                );
            })
            .await;
    }

    /// A scrubber shows a direct seek's target until it lands, and then
    /// the player again.
    #[tokio::test(start_paused = true)]
    async fn the_position_is_a_direct_seek_s_target_until_it_lands() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server = Arc::new(Server::default());
                let player = Rc::new(Player::default());
                let c = PlaybackController::new(
                    start(&server).await,
                    player.clone(),
                    local(),
                    None,
                    true,
                );
                assert_eq!(c.position(secs(10)), secs(10));
                c.seek_coalesced(secs(90));
                assert_eq!(c.position(secs(10)), secs(90));
                assert_eq!(c.position(secs(91)), secs(91));
            })
            .await;
    }

    /// While a converted stream restarts the old encode still plays: the
    /// position is the restart's target from the seek on, each newer seek's
    /// as it comes, and the player's once the new encode is there.
    #[tokio::test(start_paused = true)]
    async fn the_position_is_a_restart_s_target_until_the_new_encode_plays() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server = Arc::new(Server::default());
                server.converted.store(true, SeqCst);
                let player = Rc::new(Player::default());
                let c = PlaybackController::new(
                    start(&server).await,
                    player.clone(),
                    local(),
                    None,
                    true,
                );
                c.seek_coalesced(secs(100));
                assert_eq!(c.position(secs(10)), secs(100));
                c.seek_coalesced(secs(200));
                assert_eq!(c.position(secs(10)), secs(200));
                tokio::time::sleep(Duration::from_millis(500)).await;
                assert!(!c.restarting());
                assert_eq!(c.position(secs(201)), secs(201));
            })
            .await;
    }

    fn local_at(sought: Rc<RefCell<Vec<u64>>>) -> LocalController {
        LocalController::new(move |to: Duration| sought.borrow_mut().push(to.as_secs()))
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// A seek cut short (the catalog's length is past the file's end)
    /// holds its target only so long: the player's real position counts
    /// again after SEEK_GIVE_UP.
    #[tokio::test(start_paused = true)]
    async fn a_seek_cut_short_counts_no_more_after_a_while() {
        let c = local_at(Rc::default());
        c.on_position(secs(50));
        c.seek_to(secs(6000));
        assert_eq!(c.position(secs(5880)), secs(6000));
        tokio::time::advance(SEEK_GIVE_UP).await;
        assert_eq!(c.position(secs(5880)), secs(5880));
    }

    /// A seek snapped to a keyframe more than SEEK_LANDED off is over once
    /// the player has played on from where it landed.
    #[tokio::test(start_paused = true)]
    async fn a_snapped_seek_is_over_once_the_player_plays_on() {
        let c = local_at(Rc::default());
        c.on_position(secs(10));
        c.seek_to(secs(60));
        assert_eq!(c.position(secs(55)), secs(60));
        assert_eq!(c.position(secs(56)), secs(60));
        assert_eq!(
            c.position(Duration::from_millis(57_500)),
            Duration::from_millis(57_500)
        );
    }

    /// A short seek is not landed by the position the player gave before
    /// it: only a new one lands it.
    #[tokio::test(start_paused = true)]
    async fn a_short_seek_lands_on_a_new_position_only() {
        let c = local_at(Rc::default());
        c.on_position(secs(10));
        c.seek_to(secs(11));
        assert_eq!(c.position(secs(10)), secs(11));
        assert_eq!(
            c.position(Duration::from_millis(11_100)),
            Duration::from_millis(11_100)
        );
    }

    /// A seek that lands where it was asked still counts at once.
    #[tokio::test(start_paused = true)]
    async fn a_seek_landing_where_asked_counts_at_once() {
        let c = local_at(Rc::default());
        c.on_position(secs(10));
        c.seek_to(secs(600));
        assert_eq!(c.position(secs(10)), secs(600));
        assert_eq!(c.position(secs(601)), secs(601));
    }

    /// A file on this device goes through the same markers and seek gate,
    /// with no server: the intro is skipped once the seek there landed.
    #[test]
    fn a_local_file_skips_its_intro_through_the_same_core() {
        let sought = Rc::new(RefCell::new(Vec::new()));
        let log = sought.clone();
        let c = LocalController::new(move |to: Duration| log.borrow_mut().push(to.as_secs()))
            .with_markers(intro());
        c.length_known(Duration::from_secs(1800));
        c.seek_to(Duration::from_secs(62));
        // Still where it was: the target counts, but is not settled, so
        // the intro is offered, not skipped.
        assert_eq!(
            c.on_position(Duration::from_secs(10)),
            [MarkerAction::Offer(Some(crate::MarkerOffer::SkipIntro {
                to: Duration::from_secs(90)
            }))]
        );
        assert_eq!(c.position(Duration::from_secs(10)), Duration::from_secs(62));
        assert!(
            c.on_position(Duration::from_secs(62))
                .contains(&MarkerAction::AutoSkip {
                    to: Duration::from_secs(90)
                })
        );
        assert_eq!(*sought.borrow(), [62, 90]);
        assert_eq!(c.undo_skip(), Some(Duration::from_secs(62)));
        assert_eq!(*sought.borrow(), [62, 90, 62]);
    }

    /// A view that comes late can ask whether to show Undo: yes from the
    /// skip, no once undone.
    #[tokio::test(start_paused = true)]
    async fn a_local_skip_is_undoable_until_it_is_undone() {
        let c = local_at(Rc::default()).with_markers(intro());
        c.length_known(secs(1800));
        assert!(!c.undoable());
        c.on_position(secs(62));
        assert!(c.undoable());
        c.undo_skip();
        assert!(!c.undoable());
    }

    /// The same, and the window closes by itself.
    #[tokio::test(start_paused = true)]
    async fn a_skip_is_undoable_for_its_window() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server = Arc::new(Server::default());
                let player = Rc::new(Player::default());
                let c = PlaybackController::new(
                    start(&server).await,
                    player.clone(),
                    local(),
                    None,
                    true,
                )
                .with_markers(intro());
                c.length_known(secs(1800));
                assert!(!c.undoable());
                c.on_position(secs(62));
                assert!(c.undoable());
                tokio::time::advance(crate::markers::UNDO_WINDOW).await;
                assert!(!c.undoable());
                assert_eq!(c.undo_skip(), None);
            })
            .await;
    }

    /// Undone on a converted stream, the target is known at once, and the
    /// scrubber can go there while the old encode still plays.
    #[tokio::test(start_paused = true)]
    async fn an_undo_on_a_converted_stream_gives_its_target_at_once() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server = Arc::new(Server::default());
                server.converted.store(true, SeqCst);
                let player = Rc::new(Player::default());
                let c = PlaybackController::new(
                    start(&server).await,
                    player.clone(),
                    local(),
                    None,
                    true,
                )
                .with_markers(intro());
                c.length_known(secs(1800));
                c.on_position(secs(62));
                tokio::time::sleep(Duration::from_millis(500)).await;
                assert_eq!(c.position(secs(90)), secs(90));
                assert_eq!(c.undo_skip(), Some(secs(62)));
                assert_eq!(c.position(secs(90)), secs(62));
                tokio::time::sleep(Duration::from_millis(500)).await;
                assert_eq!(*server.seeks.lock(), [90, 62]);
            })
            .await;
    }

    /// A failed playback seeks no more: there is nothing to undo, and no
    /// target to give.
    #[tokio::test(start_paused = true)]
    async fn a_failed_playback_has_no_undo() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server = Arc::new(Server::default());
                server.converted.store(true, SeqCst);
                let player = Rc::new(Player::default());
                let c = PlaybackController::new(
                    start(&server).await,
                    player.clone(),
                    local(),
                    None,
                    true,
                )
                .with_markers(intro());
                c.length_known(secs(1800));
                server.seek_refused.store(true, SeqCst);
                c.on_position(secs(62));
                tokio::time::sleep(Duration::from_millis(500)).await;
                assert!(took(&player).iter().any(|e| e.starts_with("failed")));
                assert!(!c.undoable());
                assert_eq!(c.undo_skip(), None);
            })
            .await;
    }

    /// The server ended the playback and the SDK started it again: the
    /// player gets a new reader where the viewer was.
    #[tokio::test(start_paused = true)]
    async fn a_playback_started_again_gets_a_new_reader_where_it_was() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server = Arc::new(Server::default());
                let player = Rc::new(Player::default());
                let playback = start(&server).await;
                let _c =
                    PlaybackController::new(playback.clone(), player.clone(), local(), None, true);
                took(&player);
                playback
                    .set_state(crate::PlayerState::Playing {
                        pos: Duration::from_secs(42),
                    })
                    .unwrap();
                server.expired.store(true, SeqCst);
                playback.read(0, 1).await.unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
                assert_eq!(took(&player), ["load:2:0:Some(42)", "pause"]);
            })
            .await;
    }

    /// An app that lets go of its controller when the player is given a
    /// new reader drops it from inside the future that follows the
    /// playback's changes. That future goes back to waiting on the watch
    /// channel before its poll returns; it is dropped then, not left
    /// waiting with the app's waker for Tokio to wake, and the player is
    /// told nothing after the load (to play).
    #[test]
    fn a_controller_dropped_from_a_re_plan_s_load_ends_its_futures() {
        let runtime = one_worker();
        let server = Arc::new(Server::default());
        let playback = runtime.block_on(start(&server));
        let main_loop = PlainLoop::default();
        let driver = LetsGo::on("load");
        // The first load is the controller's own, before it is held.
        let c = PlaybackController::new(
            playback.clone(),
            driver.clone(),
            main_loop.spawn(),
            None,
            true,
        );
        driver.hold(c);
        main_loop.turn();
        // The playback is started again behind the app: a re-plan.
        server.expired.store(true, SeqCst);
        runtime.block_on(playback.read(0, 1)).unwrap();
        main_loop.run_until(|| driver.controller.borrow().is_none());
        assert!(main_loop.is_empty(), "the controller's futures outlive it");
        assert_eq!(driver.after_the_drop(), Some(vec![]));
        let woken = main_loop.foreign_wakes();
        runtime
            .block_on(runtime.spawn(async move { drop(playback) }))
            .unwrap();
        assert_eq!(main_loop.foreign_wakes(), woken);
    }
}
