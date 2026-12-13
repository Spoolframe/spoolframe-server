//! What an app's call into the SDK carries to the work it does: what an
//! embedder (the FFI) knew as the call started, such as the app's
//! current span for [`crate::TraceSource`].
//!
//! A tokio task-local stays in the task it was set in. A playback's
//! controls (a start, a seek, a track change) run in a task of their own
//! on the playback's runtime, and the call waits for it: that task is
//! still the call's work, so it is given the call's scope
//! ([`in_this_call`]). Work the SDK leaves running on its own (a stop on
//! drop, read-ahead, position reports) is part of no call, and has none.

use std::any::Any;
use std::future::Future;
use std::sync::Arc;

tokio::task_local! {
    static SCOPE: CallScope;
}

/// What the embedder knew as an app's call started, for that call's
/// work: set with [`CallScope::run`], read with [`CallScope::current`]
/// inside it, including in the tasks the SDK spawns for the call and
/// waits on.
#[derive(Clone)]
pub struct CallScope(Arc<dyn Any + Send + Sync>);

impl CallScope {
    pub fn new(value: impl Any + Send + Sync) -> Self {
        Self(Arc::new(value))
    }

    /// `work`, as the call this scope is of.
    pub fn run<F: Future>(self, work: F) -> impl Future<Output = F::Output> {
        SCOPE.scope(self, work)
    }

    /// The scope of the call this runs in, if it runs in one.
    pub fn current() -> Option<Self> {
        SCOPE.try_with(Clone::clone).ok()
    }

    /// What the scope holds, if it is a `T`.
    pub fn get<T: Any>(&self) -> Option<&T> {
        self.0.downcast_ref()
    }
}

impl std::fmt::Debug for CallScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CallScope")
    }
}

/// `work`, in the scope of the call this is made in, if any: for work the
/// call spawns as a task of its own and waits on. Taken here, before the
/// spawn, as the spawned task does not inherit it.
pub(crate) fn in_this_call<F: Future>(work: F) -> impl Future<Output = F::Output> {
    let scope = CallScope::current();
    async move {
        match scope {
            Some(scope) => scope.run(work).await,
            None => work.await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_task_the_call_waits_on_is_in_its_scope() {
        let seen = CallScope::new(7_u32)
            .run(async {
                tokio::spawn(in_this_call(async {
                    CallScope::current().and_then(|s| s.get::<u32>().copied())
                }))
                .await
                .unwrap()
            })
            .await;
        assert_eq!(seen, Some(7));
    }

    #[tokio::test]
    async fn a_task_left_running_is_in_no_call() {
        let seen = CallScope::new(7_u32)
            .run(async {
                tokio::spawn(async { CallScope::current().is_some() })
                    .await
                    .unwrap()
            })
            .await;
        assert!(!seen);
    }
}
