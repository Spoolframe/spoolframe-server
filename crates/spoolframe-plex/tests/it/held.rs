//! A fake PMS that holds each answer until enough requests are in flight
//! at once, to show which requests the catalog sends together.
//!
//! wiremock answers a request as it comes, so it cannot tell requests
//! sent together from requests sent one after another without timing
//! them. This one can: a request waits until `opens_at` are in flight,
//! then every one is answered. Requests sent one at a time never reach
//! that, so the first waits [`WAIT`], the gate opens for good, and the
//! most in flight says so. No answer depends on how long anything took.
//! Only the requests `holds` names are held and counted; the rest are
//! answered at once.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::Value;
use spoolframe_plex::PlexCatalog;
use tokio::sync::watch;

/// How long a request waits for the others before the gate opens anyway:
/// only a catalog that sends one at a time waits it, and only once.
const WAIT: Duration = Duration::from_secs(5);

/// What the fake PMS answers a path and its query with.
pub type Answer = dyn Fn(&str, &str) -> (StatusCode, Value) + Send + Sync;

/// What a request did, in the order the fake PMS saw it: its path, and
/// `?` and its query when it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seen {
    Asked(String),
    Answered(String),
}

pub struct Held {
    opens_at: usize,
    holds: Box<dyn Fn(&str) -> bool + Send + Sync>,
    in_flight: AtomicUsize,
    most: AtomicUsize,
    open: watch::Sender<bool>,
    seen: Mutex<Vec<Seen>>,
    answer: Box<Answer>,
}

impl Held {
    /// The most requests that were in flight at once.
    pub fn most(&self) -> usize {
        self.most.load(Ordering::SeqCst)
    }

    /// Every request asked and answered, in order.
    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    /// The requests asked, in order.
    pub fn asked(&self) -> Vec<String> {
        self.seen()
            .into_iter()
            .filter_map(|s| match s {
                Seen::Asked(path) => Some(path),
                Seen::Answered(_) => None,
            })
            .collect()
    }

    async fn serve(&self, uri: Uri) -> Response {
        let path = uri.path().to_owned();
        let query = uri.query().unwrap_or_default().to_owned();
        let seen = if query.is_empty() {
            path.clone()
        } else {
            format!("{path}?{query}")
        };
        self.seen.lock().unwrap().push(Seen::Asked(seen.clone()));
        let held = (self.holds)(&path);
        if held {
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(now, Ordering::SeqCst);
            if now >= self.opens_at {
                self.open.send_replace(true);
            }
            let mut open = self.open.subscribe();
            if tokio::time::timeout(WAIT, open.wait_for(|o| *o))
                .await
                .is_err()
            {
                self.open.send_replace(true);
            }
        }
        let (status, body) = (self.answer)(&path, &query);
        self.seen.lock().unwrap().push(Seen::Answered(seen));
        if held {
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
        }
        (status, axum::Json(body)).into_response()
    }
}

/// A fake PMS answering with `answer`, each answer held until `opens_at`
/// requests are in flight; and a catalog of it.
pub async fn held(
    opens_at: usize,
    answer: impl Fn(&str, &str) -> (StatusCode, Value) + Send + Sync + 'static,
) -> (Arc<Held>, PlexCatalog) {
    held_where(opens_at, |_| true, answer).await
}

/// [`held`], holding only the requests whose path `holds` names.
pub async fn held_where(
    opens_at: usize,
    holds: impl Fn(&str) -> bool + Send + Sync + 'static,
    answer: impl Fn(&str, &str) -> (StatusCode, Value) + Send + Sync + 'static,
) -> (Arc<Held>, PlexCatalog) {
    let held = Arc::new(Held {
        opens_at,
        holds: Box::new(holds),
        in_flight: AtomicUsize::new(0),
        most: AtomicUsize::new(0),
        open: watch::channel(false).0,
        seen: Mutex::new(Vec::new()),
        answer: Box::new(answer),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = held.clone();
    let app = axum::Router::new().fallback(move |uri: Uri| {
        let state = state.clone();
        async move { state.serve(uri).await }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let catalog = PlexCatalog::new(format!("http://{addr}").parse().unwrap(), None).unwrap();
    (held, catalog)
}
