//! The paired servers this device did not reach itself in this run
//! (FD-099), so a start of one's item plays through the user's own server
//! at once, rather than wait out [`crate::DIRECT_DIAL`] on every start,
//! while the paired server is dialled again in the background.
//!
//! Each dial of a paired server is an [`Attempt`]; only the server's
//! current attempt changes what is kept of it, so a dial that a later one
//! replaced, or that began before the network changed, cannot mark the
//! server again. A dial that reaches it clears the mark whatever attempt
//! it was. A mark holds while the server is dialled as it was then
//! ([`DialHints`]) and until the app's [`crate::Client::resume`]: the
//! first start after either dials and waits again.

use std::collections::HashMap;
use std::sync::Arc;

use iroh::EndpointId;
use parking_lot::Mutex;

use crate::SdkError;
use crate::client::DialHints;

#[derive(Debug, Default)]
pub(crate) struct Unreached(Arc<Mutex<Marks>>);

#[derive(Debug, Default)]
struct Marks {
    /// The next attempt's number.
    next: u64,
    servers: HashMap<EndpointId, Mark>,
}

impl Marks {
    /// `server`'s mark, while attempt `n` is the one whose end counts.
    fn current(&mut self, server: EndpointId, n: u64) -> Option<&mut Mark> {
        self.servers
            .get_mut(&server)
            .filter(|mark| mark.dialling == Some(n))
    }
}

/// A paired server dialled now, or not reached: kept while either holds.
#[derive(Debug)]
struct Mark {
    /// Where it was to be found when the attempt began.
    hints: DialHints,
    /// Its dial did not answer.
    unreached: bool,
    /// The attempt whose end counts, while it is on its way.
    dialling: Option<u64>,
}

/// What a start does about a paired server ([`Unreached::start`]).
#[derive(Debug)]
pub(crate) enum Start {
    /// Dial it and wait, up to [`crate::DIRECT_DIAL`].
    Dial(Attempt),
    /// Not reached in this run: play through the user's own server at
    /// once, and dial it again with the attempt, if there is one; there
    /// is none while another is on its way.
    Proxy(Option<Attempt>),
}

/// A dial of a paired server, from [`Unreached::start`]: its end is told
/// with [`Attempt::finish`]. Dropped unfinished (its task was cancelled
/// or panicked), it is on its way no more, so a later start may dial again.
#[derive(Debug)]
#[must_use = "an attempt is told how its dial ended"]
pub(crate) struct Attempt {
    marks: Arc<Mutex<Marks>>,
    server: EndpointId,
    n: u64,
    finished: bool,
}

/// The attempt a start stopped waiting for, to tell [`Unreached`] so
/// ([`Unreached::timed_out`]) while the dial goes on in its task.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Waited {
    server: EndpointId,
    n: u64,
}

impl Unreached {
    /// A start of `server`'s item, dialled as `hints` say now; `open`:
    /// this device has a connection to it already, by whatever route, so
    /// it is not unreached.
    pub(crate) fn start(&self, server: EndpointId, hints: DialHints, open: bool) -> Start {
        let mut marks = self.0.lock();
        if open {
            marks.servers.remove(&server);
        }
        let n = marks.next;
        marks.next += 1;
        let attempt = || Attempt {
            marks: self.0.clone(),
            server,
            n,
            finished: false,
        };
        match marks.servers.get_mut(&server) {
            Some(mark) if mark.unreached && mark.hints == hints => {
                if mark.dialling.is_some() {
                    // Its dial is still on its way; this one plays
                    // through the user's own server and dials nothing.
                    Start::Proxy(None)
                } else {
                    mark.dialling = Some(n);
                    Start::Proxy(Some(attempt()))
                }
            }
            // Never unreached, or unreached by another way than now's.
            _ => {
                marks.servers.insert(
                    server,
                    Mark {
                        hints,
                        unreached: false,
                        dialling: Some(n),
                    },
                );
                Start::Dial(attempt())
            }
        }
    }

    /// A start stopped waiting for `waited` at [`crate::DIRECT_DIAL`]:
    /// the server is unreached, while that dial, on its way still, is the
    /// one whose end counts. Nothing when the dial ended first, or a later
    /// one replaced it.
    pub(crate) fn timed_out(&self, waited: Waited) {
        if let Some(mark) = self.0.lock().current(waited.server, waited.n) {
            mark.unreached = true;
        }
    }

    /// The app came back ([`crate::Client::resume`]): the network may be
    /// another, so no server counts as unreached, and no dial on its way
    /// now marks one.
    pub(crate) fn resumed(&self) {
        self.0.lock().servers.clear();
    }

    /// Whether `server` counts as unreached now.
    #[cfg(test)]
    fn is_unreached(&self, server: EndpointId) -> bool {
        self.0
            .lock()
            .servers
            .get(&server)
            .is_some_and(|m| m.unreached)
    }
}

impl Attempt {
    /// What a start that stops waiting for this attempt tells
    /// [`Unreached::timed_out`].
    pub(crate) fn waited(&self) -> Waited {
        Waited {
            server: self.server,
            n: self.n,
        }
    }

    /// The dial ended `dialled`. Reached, the server is waited for at
    /// each start again. Not answered (a network error), it is unreached,
    /// if this is its current attempt. Refused otherwise (another server
    /// at its key, a closed link): the mark goes, so the next start dials
    /// it and is told why.
    pub(crate) fn finish<T>(mut self, dialled: &Result<T, SdkError>) {
        self.finished = true;
        let mut marks = self.marks.lock();
        match dialled {
            Ok(_) => {
                marks.servers.remove(&self.server);
            }
            Err(e) => {
                let Some(mark) = marks.current(self.server, self.n) else {
                    return;
                };
                if e.is_transport() {
                    mark.unreached = true;
                    mark.dialling = None;
                } else {
                    marks.servers.remove(&self.server);
                }
            }
        }
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let mut marks = self.marks.lock();
        let Some(mark) = marks.current(self.server, self.n) else {
            return;
        };
        mark.dialling = None;
        if !mark.unreached {
            marks.servers.remove(&self.server);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use super::*;

    fn server(n: u8) -> EndpointId {
        iroh::SecretKey::from_bytes(&[n; 32]).public()
    }

    fn at(addr: &str) -> DialHints {
        DialHints {
            manual: Some(vec![addr.parse::<SocketAddr>().unwrap()]),
            ..DialHints::default()
        }
    }

    fn here() -> DialHints {
        at("192.0.2.1:4433")
    }

    fn unanswered() -> Result<(), SdkError> {
        Err(SdkError::Unreachable("no answer".into()))
    }

    fn dial(start: Start) -> Attempt {
        match start {
            Start::Dial(attempt) => attempt,
            Start::Proxy(_) => panic!("proxied, not dialled"),
        }
    }

    fn redial(start: Start) -> Attempt {
        match start {
            Start::Proxy(Some(attempt)) => attempt,
            other => panic!("not a proxied start that dials again: {other:?}"),
        }
    }

    fn is_proxy_alone(start: &Start) -> bool {
        matches!(start, Start::Proxy(None))
    }

    /// A server unreached at a start's timeout, then by its dial's end:
    /// the next start proxies and dials it again.
    fn unreached_one(u: &Unreached, s: EndpointId) {
        let first = dial(u.start(s, here(), false));
        u.timed_out(first.waited());
        first.finish(&unanswered());
        assert!(u.is_unreached(s));
    }

    #[test]
    fn a_server_never_dialled_is_dialled() {
        let u = Unreached::default();
        let _ = dial(u.start(server(1), here(), false));
    }

    #[test]
    fn a_timed_out_dial_proxies_the_next_start_without_a_second_dial() {
        let u = Unreached::default();
        let s = server(1);
        let first = dial(u.start(s, here(), false));
        u.timed_out(first.waited());
        // The first dial is on its way still: no other.
        assert!(is_proxy_alone(&u.start(s, here(), false)));
        assert!(is_proxy_alone(&u.start(s, here(), false)));
        first.finish(&unanswered());
        let _again = redial(u.start(s, here(), false));
    }

    #[test]
    fn a_dial_that_fails_at_once_on_the_network_marks_the_server() {
        let u = Unreached::default();
        let s = server(1);
        dial(u.start(s, here(), false)).finish(&unanswered());
        let _again = redial(u.start(s, here(), false));
    }

    #[test]
    fn concurrent_starts_of_an_unreached_server_dial_it_again_once() {
        let u = Unreached::default();
        let s = server(1);
        unreached_one(&u, s);
        let again = redial(u.start(s, here(), false));
        for _ in 0..3 {
            assert!(is_proxy_alone(&u.start(s, here(), false)));
        }
        again.finish(&unanswered());
        let _next = redial(u.start(s, here(), false));
    }

    #[test]
    fn a_redial_that_reaches_the_server_ends_the_mark() {
        let u = Unreached::default();
        let s = server(1);
        unreached_one(&u, s);
        redial(u.start(s, here(), false)).finish(&Ok(()));
        let _ = dial(u.start(s, here(), false));
    }

    #[test]
    fn a_timeout_after_the_dial_reached_the_server_does_not_mark_it() {
        let u = Unreached::default();
        let s = server(1);
        let first = dial(u.start(s, here(), false));
        let waited = first.waited();
        first.finish(&Ok(()));
        u.timed_out(waited);
        assert!(!u.is_unreached(s));
        let _ = dial(u.start(s, here(), false));
    }

    #[test]
    fn a_late_answer_to_a_timed_out_dial_ends_the_mark() {
        let u = Unreached::default();
        let s = server(1);
        let first = dial(u.start(s, here(), false));
        u.timed_out(first.waited());
        first.finish(&Ok(()));
        let _ = dial(u.start(s, here(), false));
    }

    #[test]
    fn an_identity_refusal_on_a_redial_ends_the_mark() {
        let u = Unreached::default();
        let s = server(1);
        unreached_one(&u, s);
        let refused: Result<(), SdkError> = Err(SdkError::ServerIdChanged {
            endpoint_id: crate::client::endpoint_key(&s),
            saved: spoolframe_protocol::ServerId::from_bytes([1; 10]).to_string(),
            now: spoolframe_protocol::ServerId::from_bytes([2; 10]),
        });
        redial(u.start(s, here(), false)).finish(&refused);
        // The next start dials, and so hears the refusal itself.
        let _ = dial(u.start(s, here(), false));
    }

    #[test]
    fn a_failure_not_of_the_network_does_not_mark_the_server() {
        let u = Unreached::default();
        let s = server(1);
        dial(u.start(s, here(), false))
            .finish(&Err::<(), _>(SdkError::UnknownServer(s.to_string())));
        assert!(!u.is_unreached(s));
        let _ = dial(u.start(s, here(), false));
    }

    #[test]
    fn a_redial_dropped_unfinished_lets_a_later_start_dial_again() {
        let u = Unreached::default();
        let s = server(1);
        unreached_one(&u, s);
        drop(redial(u.start(s, here(), false)));
        let _ = redial(u.start(s, here(), false));
    }

    #[test]
    fn a_first_dial_dropped_unfinished_marks_nothing() {
        let u = Unreached::default();
        let s = server(1);
        drop(dial(u.start(s, here(), false)));
        assert!(!u.is_unreached(s));
        let _ = dial(u.start(s, here(), false));
    }

    #[test]
    fn an_open_connection_ends_the_mark() {
        let u = Unreached::default();
        let s = server(1);
        unreached_one(&u, s);
        let _ = dial(u.start(s, here(), true));
    }

    #[test]
    fn a_server_dialled_elsewhere_now_is_dialled_and_waited_for() {
        let u = Unreached::default();
        let s = server(1);
        unreached_one(&u, s);
        let _ = dial(u.start(s, at("198.51.100.7:4433"), false));
    }

    #[test]
    fn the_app_coming_back_ends_every_mark() {
        let u = Unreached::default();
        unreached_one(&u, server(1));
        unreached_one(&u, server(2));
        u.resumed();
        let _ = dial(u.start(server(1), here(), false));
        let _ = dial(u.start(server(2), here(), false));
    }

    #[test]
    fn a_dial_from_before_the_app_came_back_marks_nothing() {
        let u = Unreached::default();
        let s = server(1);
        let first = dial(u.start(s, here(), false));
        u.timed_out(first.waited());
        u.resumed();
        first.finish(&unanswered());
        assert!(!u.is_unreached(s));
    }

    #[test]
    fn a_dial_a_later_one_replaced_marks_nothing() {
        let u = Unreached::default();
        let s = server(1);
        let old = dial(u.start(s, here(), false));
        let new = dial(u.start(s, at("198.51.100.7:4433"), false));
        old.finish(&unanswered());
        assert!(!u.is_unreached(s));
        new.finish(&Ok(()));
        assert!(!u.is_unreached(s));
    }

    #[test]
    fn marks_are_per_server() {
        let u = Unreached::default();
        unreached_one(&u, server(1));
        let _ = dial(u.start(server(2), here(), false));
    }
}
