//! One fill of a cache entry shared by every caller that asks for it while
//! it runs: a single flight.
//!
//! A cache that misses fills itself as often as it is asked until the
//! first fill is kept. Ten callers that miss together, a client's pages
//! asked at once or a filter's values on every screen, walk every source
//! ten times. Here the first caller starts the fill and the rest await
//! it; they all get its answer, the error too.
//!
//! The fill is a future the callers poll together ([`Shared`]), not a
//! task of its own: it runs while any of them waits, and is dropped, its
//! requests with it, when every one of them stops waiting. The map holds
//! it weakly, so a fill nobody waits for is gone, not left half-done.
//!
//! A flight belongs to a generation of what it fills: a caller after the
//! generation changed (a watch state saved, a library changed) starts a
//! fill of its own rather than join one that began before. Keeping the
//! answer is the fill's own job, and it checks the generation then: the
//! flight does not know the cache.
//!
//! The map's lock is never held across an await.

use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::sync::Arc;

use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, Shared, WeakShared};
use parking_lot::Mutex;

/// The most flights at once. Past it a fill runs uncoordinated, as it
/// would without flights, rather than the map growing without bound.
const MOST: usize = 256;

/// What every caller of one flight gets.
pub type Answer<V, E> = Result<Arc<V>, Arc<E>>;

type Fill<V, E> = Shared<BoxFuture<'static, Answer<V, E>>>;

/// How a caller came by its answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// It started the fill.
    Leader,
    /// It awaited a fill another caller started.
    Joined,
    /// There were too many flights: it filled alone.
    Bypass,
}

impl Role {
    /// As a span's field or a metric's label.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Leader => "leader",
            Role::Joined => "joined",
            Role::Bypass => "bypass",
        }
    }
}

struct Flight<V, E> {
    generation: u64,
    fill: WeakShared<BoxFuture<'static, Answer<V, E>>>,
}

/// The fills running, by key.
pub struct Flights<K, V, E> {
    running: Mutex<HashMap<K, Flight<V, E>>>,
}

impl<K, V, E> Default for Flights<K, V, E> {
    fn default() -> Self {
        Self {
            running: Mutex::new(HashMap::new()),
        }
    }
}

impl<K, V, E> std::fmt::Debug for Flights<K, V, E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Flights")
            .field("running", &self.running.lock().len())
            .finish()
    }
}

impl<K, V, E> Flights<K, V, E>
where
    K: Hash + Eq + Clone,
    V: Send + Sync + 'static,
    E: Send + Sync + 'static,
{
    /// The answer for `key` in `generation`: the running fill's, joined,
    /// or `fill`'s, started here. A fill answers an `Arc` so that what it
    /// keeps and what its callers get are one value.
    pub async fn run<F>(&self, key: K, generation: u64, fill: F) -> (Answer<V, E>, Role)
    where
        F: Future<Output = Result<Arc<V>, E>> + Send + 'static,
    {
        let (shared, role) = match self.join_or_start(&key, generation, fill) {
            Ok(found) => found,
            Err(fill) => return (fill.await.map_err(Arc::new), Role::Bypass),
        };
        let answer = shared.clone().await;
        self.land(&key, &shared);
        (answer, role)
    }

    /// The running fill for `key` in `generation`, or `fill` started as
    /// it; `fill` back when there are too many to start one.
    fn join_or_start<F>(&self, key: &K, generation: u64, fill: F) -> Result<(Fill<V, E>, Role), F>
    where
        F: Future<Output = Result<Arc<V>, E>> + Send + 'static,
    {
        let mut running = self.running.lock();
        if let Some(shared) = running
            .get(key)
            .filter(|f| f.generation == generation)
            .and_then(|f| f.fill.upgrade())
        {
            return Ok((shared, Role::Joined));
        }
        if running.len() >= MOST {
            running.retain(|_, f| f.fill.upgrade().is_some());
            if running.len() >= MOST {
                return Err(fill);
            }
        }
        let shared: Fill<V, E> = fill.map(|r| r.map_err(Arc::new)).boxed().shared();
        // Not polled yet, so not finished: it has a weak handle.
        if let Some(weak) = shared.downgrade() {
            running.insert(
                key.clone(),
                Flight {
                    generation,
                    fill: weak,
                },
            );
        }
        Ok((shared, Role::Leader))
    }

    /// The fill for `key` ended: it is no longer joined, unless a newer
    /// one has taken its place.
    fn land(&self, key: &K, shared: &Fill<V, E>) {
        let mut running = self.running.lock();
        let same = running
            .get(key)
            .and_then(|f| f.fill.upgrade())
            .is_some_and(|f| f.ptr_eq(shared));
        if same {
            running.remove(key);
        }
    }

    /// No later caller joins a fill whose key `which` names: it began
    /// before what it reads changed.
    pub fn forget(&self, which: impl Fn(&K) -> bool) {
        self.running.lock().retain(|k, _| !which(k));
    }

    /// How many fills are running, for tests.
    pub fn running(&self) -> usize {
        self.running
            .lock()
            .values()
            .filter(|f| f.fill.upgrade().is_some())
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::future::join_all;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::oneshot;

    type Test = Flights<&'static str, u32, String>;
    type Run<'a> = Pin<Box<dyn Future<Output = (Answer<u32, String>, Role)> + Send + 'a>>;

    /// Fills that count themselves; the first answers what `go` sends.
    /// The others are only ever joined, never run.
    struct Fills {
        count: Arc<AtomicUsize>,
        go: Option<oneshot::Receiver<Result<u32, String>>>,
    }

    impl Fills {
        fn new() -> (Self, oneshot::Sender<Result<u32, String>>) {
            let (tx, rx) = oneshot::channel();
            let fills = Self {
                count: Arc::default(),
                go: Some(rx),
            };
            (fills, tx)
        }

        fn next(&mut self) -> BoxFuture<'static, Result<Arc<u32>, String>> {
            let count = self.count.clone();
            let go = self.go.take();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                match go {
                    Some(go) => go
                        .await
                        .unwrap_or_else(|_| Err("dropped".into()))
                        .map(Arc::new),
                    None => Err("a second fill ran".into()),
                }
            }
            .boxed()
        }

        fn count(&self) -> usize {
            self.count.load(Ordering::SeqCst)
        }
    }

    /// `n` callers of `key`, each polled once, so each has started or
    /// joined before any finishes.
    async fn started<'a>(flights: &'a Test, fills: &mut Fills, n: usize) -> Vec<Run<'a>> {
        let mut runs: Vec<Run<'a>> = Vec::new();
        for _ in 0..n {
            let mut run: Run<'a> = Box::pin(flights.run("k", 0, fills.next()));
            assert!(run.as_mut().now_or_never().is_none());
            runs.push(run);
        }
        runs
    }

    async fn callers_share_one_fill(n: usize) {
        let flights = Test::default();
        let (mut fills, go) = Fills::new();
        let runs = started(&flights, &mut fills, n).await;
        go.send(Ok(7)).unwrap();
        let answers = join_all(runs).await;
        assert_eq!(fills.count(), 1);
        assert!(answers.iter().all(|(a, _)| a.as_deref() == Ok(&7)));
        let leaders = answers.iter().filter(|(_, r)| *r == Role::Leader).count();
        assert_eq!(leaders, 1);
        assert_eq!(flights.running(), 0);
    }

    #[tokio::test]
    async fn ten_callers_together_share_one_fill() {
        callers_share_one_fill(10).await;
    }

    #[tokio::test]
    async fn a_hundred_callers_together_share_one_fill() {
        callers_share_one_fill(100).await;
    }

    #[tokio::test]
    async fn other_keys_fill_on_their_own() {
        let flights = Test::default();
        let (_, a) = flights.run("a", 0, async { Ok(Arc::new(1)) }).await;
        let (_, b) = flights.run("b", 0, async { Ok(Arc::new(2)) }).await;
        assert_eq!((a, b), (Role::Leader, Role::Leader));
    }

    #[tokio::test]
    async fn a_failure_reaches_every_caller_and_the_next_fills_again() {
        let flights = Test::default();
        let (mut fills, go) = Fills::new();
        let runs = started(&flights, &mut fills, 3).await;
        go.send(Err("down".into())).unwrap();
        for (answer, _) in join_all(runs).await {
            assert_eq!(answer.unwrap_err().as_str(), "down");
        }
        let (answer, role) = flights.run("k", 0, async { Ok(Arc::new(2)) }).await;
        assert_eq!((answer.as_deref(), role), (Ok(&2), Role::Leader));
    }

    #[tokio::test]
    async fn a_caller_after_forget_fills_again() {
        let flights = Test::default();
        let (mut fills, go) = Fills::new();
        let mut first = started(&flights, &mut fills, 1).await;
        flights.forget(|k| *k == "k");
        let (answer, role) = flights.run("k", 0, async { Ok(Arc::new(2)) }).await;
        assert_eq!((answer.as_deref(), role), (Ok(&2), Role::Leader));
        go.send(Ok(1)).unwrap();
        assert_eq!(first.pop().unwrap().await.0.as_deref(), Ok(&1));
    }

    #[tokio::test]
    async fn a_caller_of_a_newer_generation_fills_again() {
        let flights = Test::default();
        let (mut fills, _go) = Fills::new();
        let _first = started(&flights, &mut fills, 1).await;
        let (_, role) = flights.run("k", 1, async { Ok(Arc::new(2)) }).await;
        assert_eq!(role, Role::Leader);
    }

    #[tokio::test]
    async fn one_caller_gone_leaves_the_others_their_answer() {
        let flights = Test::default();
        let (mut fills, go) = Fills::new();
        let mut runs = started(&flights, &mut fills, 3).await;
        // The leader goes.
        drop(runs.remove(0));
        go.send(Ok(7)).unwrap();
        for (answer, _) in join_all(runs).await {
            assert_eq!(answer.as_deref(), Ok(&7));
        }
        assert_eq!(fills.count(), 1);
    }

    #[tokio::test]
    async fn every_caller_gone_drops_the_fill() {
        let flights = Test::default();
        let (mut fills, go) = Fills::new();
        let runs = started(&flights, &mut fills, 3).await;
        drop(runs);
        assert!(go.is_closed(), "the fill still holds its receiver");
        assert_eq!(flights.running(), 0);
        let (_, role) = flights.run("k", 0, async { Ok(Arc::new(2)) }).await;
        assert_eq!(role, Role::Leader);
    }
}
