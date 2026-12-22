//! Where a test holds a sign-in mid-way through a race: each [`Hold`] is
//! a no-op until a test arms it, then the next time a sign-in reaches it,
//! it says so and waits to be let go. As the federation's
//! (`spoolframe-peering`), for the session crate's own races, and through
//! `test-support` for the integration tests' ([`crate::auth::Auth::hold_next_pin_check`]).

/// A test's hold on the next sign-in that reaches it.
#[derive(Debug, Default)]
pub(crate) struct Hold(
    parking_lot::Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
);

impl Hold {
    /// Hold the next one: what says it is held there, and what lets it go
    /// on.
    pub(crate) fn next(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (reached, held) = tokio::sync::oneshot::channel();
        let (go, going) = tokio::sync::oneshot::channel();
        *self.0.lock() = Some((reached, going));
        (held, go)
    }

    pub(crate) async fn here(&self) {
        let held = self.0.lock().take();
        if let Some((reached, go)) = held {
            let _ = reached.send(());
            let _ = go.await;
        }
    }
}

/// Every hold a sign-in has.
#[derive(Debug, Default)]
pub(crate) struct Holds {
    /// A password login once its password is verified, before its session
    /// is opened: where a reset, change or removal races it.
    pub(crate) password_verified: Hold,
    /// A passkey sign-in once its signature is verified, before its use is
    /// kept: where removing the passkey, or another sign-in, races it.
    pub(crate) passkey_verified: Hold,
    /// A PIN check once the PIN is verified, before it is answered: where
    /// a switch of profiles on the connection races an unlock.
    pub(crate) pin_checked: Hold,
    /// A device's sign-in once its approval is authorised (a code claimed,
    /// an offer redeemed), before its session is written.
    pub(crate) device_approved: Hold,
}
