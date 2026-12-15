//! One event stream per configured Plex server (RFC-007), following the
//! catalog as it is replaced: a server added gets a stream, one removed
//! loses its own, and one whose address or token changed gets a new one.
//! A server that stays the same keeps its stream through a replace, and
//! looks its items' parents up in the new catalog's kept items.
//!
//! Each stream changes the live catalog's table of changes
//! ([`spoolframe_plex::changes`]), which every cache of the catalog
//! follows. What each stream did is counted by server, and the counts
//! outlive a replace, as the metrics read them.

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use spoolframe_plex::{EventCounts, EventStats, KeptLink, Listener, StreamTarget};

use super::Composite;

/// A stream being followed, and what it was opened with: not the
/// catalog, which a replace would otherwise keep alive with its caches.
struct Running {
    target: StreamTarget,
    kept: KeptLink,
    task: tokio::task::JoinHandle<()>,
}

/// The streams being followed, by server id, and what each counted.
#[derive(Default)]
pub struct Listening {
    running: Mutex<HashMap<String, Running>>,
    stats: Mutex<HashMap<String, Arc<EventStats>>>,
    /// The tasks of streams stopped, by server id, until they end: a new
    /// stream of the same server begins once its old one has ended, so
    /// the old one, ending, never marks the new one down (review of PR
    /// #87: an abort is only asked for).
    ending: Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
}

impl std::fmt::Debug for Listening {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Listening")
            .field("servers", &self.running.lock().len())
            .finish()
    }
}

impl Listening {
    /// Follow the streams of `composite`'s servers, and only those: none
    /// without one. Must run on a Tokio runtime.
    pub fn follow(&self, composite: Option<&Composite>) {
        let wanted = composite.map_or(&[][..], Composite::servers);
        let mut running = self.running.lock();
        let mut ending = self.ending.lock();
        ending.retain(|_, task| !task.is_finished());
        let stopped = running.extract_if(|id, stream| {
            let same = wanted
                .iter()
                .find(|s| s.id == *id && s.catalog.same_stream(&stream.target));
            if let Some(source) = same {
                stream.kept.point_at(&source.catalog);
            }
            same.is_none()
        });
        for (id, stream) in stopped {
            stream.task.abort();
            ending.insert(id, stream.task);
        }
        let mut stats = self.stats.lock();
        stats.retain(|id, _| wanted.iter().any(|s| s.id == *id));
        for source in wanted {
            if running.contains_key(&source.id) {
                continue;
            }
            let counted = stats.entry(source.id.clone()).or_default().clone();
            let listener = match Listener::new(&source.catalog, counted) {
                Ok(listener) => listener,
                Err(e) => {
                    tracing::warn!(
                        server = %source.id,
                        error = %e,
                        "cannot make the client for a Plex event stream: not following it"
                    );
                    continue;
                }
            };
            let kept = listener.kept_link();
            let before = ending.remove(&source.id);
            let task = tokio::spawn(async move {
                if let Some(before) = before {
                    // Its result is its abort.
                    let _ = before.await;
                }
                listener.run().await;
            });
            running.insert(
                source.id.clone(),
                Running {
                    target: source.catalog.stream_target(),
                    kept,
                    task,
                },
            );
        }
    }

    /// What each server's stream did, by server id, in id order.
    pub fn counts(&self) -> Vec<(String, EventCounts)> {
        let mut counts: Vec<_> = self
            .stats
            .lock()
            .iter()
            .map(|(id, stats)| (id.clone(), stats.counts()))
            .collect();
        counts.sort_by(|a, b| a.0.cmp(&b.0));
        counts
    }

    /// How many streams are followed now.
    pub fn streams(&self) -> usize {
        self.running.lock().len()
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        for stream in self.running.get_mut().values() {
            stream.task.abort();
        }
        for task in self.ending.get_mut().values() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::PlexSource;
    use spoolframe_plex::{Changes, PlexCatalog};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A PMS at a port of its own whose event stream opens, says
    /// nothing, and stays open; or, when `answers` is false, one that
    /// takes the connection and never answers.
    async fn pms(answers: bool) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut open = Vec::new();
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                if answers {
                    let mut asked = [0u8; 1024];
                    let _ = socket.read(&mut asked).await;
                    socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                              transfer-encoding: chunked\r\n\r\n",
                        )
                        .await
                        .unwrap();
                }
                open.push(socket);
            }
        });
        format!("http://{address}")
    }

    fn composite(base: &str, changes: &Arc<Changes>) -> Composite {
        let id = crate::catalog::FIRST_PLEX_SERVER;
        Composite::new(
            vec![PlexSource {
                id: id.into(),
                name: id.into(),
                named: true,
                catalog: Arc::new(
                    PlexCatalog::new(base.parse().unwrap(), None)
                        .unwrap()
                        .following(changes.clone(), id),
                ),
            }],
            None,
        )
    }

    async fn until(what: &str, done: impl Fn() -> bool) {
        for _ in 0..500 {
            if done() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("never: {what}");
    }

    /// A server's address changed while its stream was up, to one that
    /// does not answer: the old stream's being up is not left counted,
    /// nor its server followed, while the new one waits.
    #[tokio::test]
    async fn a_replaced_stream_leaves_its_server_down_until_the_new_one_is_up() {
        let changes = Changes::new();
        let server = crate::catalog::FIRST_PLEX_SERVER;
        let listening = Listening::default();
        let connected = || listening.counts().first().is_some_and(|(_, c)| c.connected);
        listening.follow(Some(&composite(&pms(true).await, &changes)));
        until("the stream is up", || {
            connected() && changes.following(server)
        })
        .await;
        listening.follow(Some(&composite(&pms(false).await, &changes)));
        until("the old stream is down", || {
            !connected() && !changes.following(server)
        })
        .await;
    }
}
