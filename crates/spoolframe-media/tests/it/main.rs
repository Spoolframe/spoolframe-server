//! Every integration test of spoolframe-media, as modules of one test binary: each
//! file directly under `tests/` would be a binary of its own, linking the
//! crate and all its dependencies again. A new test goes in as a module
//! here, never as a new file under `tests/`.
#![allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]

mod dvb;
mod hvcc;
mod keyframes;
mod ocr;
mod picture;
mod prober;
mod records;
mod samples;
mod sandbox;
mod subsync;
mod vobsub;
