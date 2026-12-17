//! Every integration test of spoolframe-client-sdk, as modules of one test
//! binary: each file directly under `tests/` would be a binary of its own,
//! linking the crate and all its dependencies again. A new test goes in as
//! a module here, never as a new file under `tests/`.

mod addresses;
mod cancel;
mod closing;
mod device_sign_in_replay;
mod features;
mod invite_lookup;
mod key_exchange;
mod lan_info;
mod leave;
mod noting;
mod one_time_password;
mod paired_dial;
mod paired_stop;
mod pin_required;
mod playlists;
mod reachability;
mod reconnect;
mod search;
mod sign_out;
mod stalls;
mod stream_window;
mod streams;
mod stub;
mod web_url;
