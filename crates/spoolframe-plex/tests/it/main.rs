//! Every integration test of spoolframe-plex, as modules of one test binary: each
//! file directly under `tests/` would be a binary of its own, linking the
//! crate and all its dependencies again. A new test goes in as a module
//! here, never as a new file under `tests/`.
#![allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]

mod browse;
mod by_id;
mod check_paths;
mod events;
mod held;
mod http;
mod inspect;
mod live_pms;
mod search;
mod values;
mod watch;
