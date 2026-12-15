//! The tests run with the catalog's scope check strict (P9-12).
//!
//! A catalog read outside any scope panics in a debug or `test-support`
//! build and is served nothing in a release build
//! (`catalog::scope::STRICT`). The suite relies on the panic, and on the
//! count `TestServer::stop` asserts, both of which only a strict build has:
//! a test run without either would pass with a read that names no one.
//! That happens when the `test-support` feature does not reach the crate
//! that holds `catalog::scope`, as it may once the library is split into
//! crates (RFC-016 §5.1), and the suite is run in the release profile. So
//! this fails such a build by name, instead of letting it pass quietly.

use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::support::alone;

#[test]
fn a_spawn_outside_any_request_panics_in_the_test_build() {
    // `carry` outside any scope: the cheapest strict-only panic, with no
    // runtime and no catalog. It counts toward `unscoped_reads`, which is
    // per process and which every `TestServer::stop` asserts is zero, so
    // it runs in a process of its own: under `cargo test` the other tests
    // share this one, and nextest's process per test is not to be relied on.
    if !alone("strict_scope::a_spawn_outside_any_request_panics_in_the_test_build") {
        return;
    }
    let caught = catch_unwind(AssertUnwindSafe(|| {
        drop(spoolframe_server::catalog::scope::carry(async {}));
    }));
    let message = caught
        .err()
        .and_then(|panic| {
            panic
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| panic.downcast_ref::<String>().cloned())
        })
        .unwrap_or_default();
    assert!(
        message.contains("catalog::scope::carry outside a request"),
        "the catalog's scope check is not strict in this test build, so a catalog read \
         that names no scope passes unseen: build the tests with spoolframe-server's \
         `test-support` feature, and make it reach the crate that holds \
         `catalog::scope` (got panic {message:?})"
    );
}
