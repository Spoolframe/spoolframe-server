//! Where a test holds the SDK's background work mid-way, to make what
//! it races deterministic: each [`Held`] is a no-op until a test arms
//! it, then the work that reaches it says so and waits to be let go.
//! Built for `cfg(test)` and for the `test-holds` feature the server's
//! integration tests turn on; never in an app. The shape of
//! `spoolframe_library::test_holds`.

use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::{Notify, watch};

/// A hold on the work that reaches it: how many are at it now, and what
/// lets them go on.
#[derive(Debug)]
pub struct Held {
    holding: AtomicBool,
    at_it: watch::Sender<usize>,
    go_on: Notify,
}

impl Default for Held {
    fn default() -> Self {
        Self {
            holding: AtomicBool::new(false),
            at_it: watch::Sender::new(0),
            go_on: Notify::new(),
        }
    }
}

impl Held {
    /// From now on, what reaches this waits here.
    pub fn hold(&self) {
        self.holding.store(true, Ordering::Release);
    }

    /// Wait here while held, counted among those at it until let go: the
    /// SDK's side.
    pub(crate) async fn wait(&self) {
        if !self.holding.load(Ordering::Acquire) {
            return;
        }
        struct Leaving<'a>(&'a Held);
        impl Drop for Leaving<'_> {
            fn drop(&mut self) {
                self.0.at_it.send_modify(|n| *n -= 1);
            }
        }
        // Waiting before it is counted: a release the moment the test
        // sees it at it is not missed.
        let notified = self.go_on.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        // Let go between the look above and the wait taking its place:
        // not waited for.
        if !self.holding.load(Ordering::Acquire) {
            return;
        }
        self.at_it.send_modify(|n| *n += 1);
        let _leaving = Leaving(self);
        notified.await;
    }

    /// Until `n` are at it, within 30 s.
    pub async fn until_at_it(&self, n: usize) {
        let mut at_it = self.at_it.subscribe();
        let waited = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            at_it.wait_for(|at| *at == n),
        )
        .await;
        assert!(waited.is_ok(), "{} at it, not {n}", *self.at_it.borrow());
    }

    /// Let those at it go on; what reaches it after is held still.
    pub fn release(&self) {
        self.go_on.notify_waiters();
    }

    /// Let those at it go on, and hold nothing from now on.
    pub fn let_go(&self) {
        self.holding.store(false, Ordering::Release);
        self.go_on.notify_waiters();
    }
}

/// The holds of the downloads' work ([`crate::Downloads::holds`]).
#[derive(Debug, Default)]
pub struct DownloadHolds {
    /// After a download is written Done, before the server is told it
    /// finished.
    pub done: Held,
    /// After each piece of a transfer is written, its file still being
    /// transferred.
    pub transfer_piece: Held,
    /// Before a done download's file is first read back.
    pub reread_starting: Held,
    /// After each step of a read back.
    pub reread_stepped: Held,
    /// A read back found the device busy, before it waits for it to be
    /// quiet.
    pub reread_waiting: Held,
    /// A read back has its result, before it is written.
    pub reread_deciding: Held,
    /// After what a read back found is written (passed, downloaded
    /// again, or failed), or it was left.
    pub reread_decided: Held,
}
