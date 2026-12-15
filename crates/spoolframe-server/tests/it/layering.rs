//! The ratchet of RFC-016: while the library is split into crates, no
//! module gains a dependency that the split would have to cut again.
//!
//! `scripts/layers/layers.json` assigns each top-level module of `src/` to
//! the crate it moves to, and lists the forbidden edges (a module naming
//! one of a crate above its own, or of its sibling handler) that exist
//! today. `scripts/layers/layers.py check` builds the module graph of the
//! real source, production and test code apart, and fails on a forbidden
//! edge that is not listed, and on a listed edge that is gone. So the list
//! can only shrink: each step of the split deletes the entries it fixed,
//! and nothing new is added meanwhile. lib.rs may only declare modules:
//! a path through the crate root names none, so the check refuses one.
//!
//! The script is Python because it reads the source as text and has to
//! run before any of the crates exist; `python3` is in the devenv shell.

use std::path::PathBuf;
use std::process::Command;

/// The workspace's root: nextest sets `CARGO_MANIFEST_DIR` at run time,
/// pointed at the checkout when an archived test runs elsewhere (CI's
/// shards), so it is read then rather than when the test was built.
fn workspace() -> PathBuf {
    let manifest = std::env::var_os("CARGO_MANIFEST_DIR")
        .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from);
    manifest.join("../..")
}

/// `layers.py check`, with `args` after it, run from the workspace: its
/// output, whatever it decided.
fn check(args: &[&str]) -> std::process::Output {
    let root = workspace();
    let script = root.join("scripts/layers/layers.py");
    // `-I`: nothing in the environment or the user's site-packages changes
    // what the script reads or reports.
    match Command::new("python3")
        .arg("-I")
        .arg(&script)
        .arg("check")
        .args(args)
        .current_dir(&root)
        .output()
    {
        Ok(output) => output,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => panic!(
            "python3 is needed to check the crate layering ({}), and is not on PATH: \
             run the tests in the devenv shell, which has it",
            script.display()
        ),
        Err(e) => panic!("could not run {}: {e}", script.display()),
    }
}

#[test]
fn no_module_gains_a_dependency_the_crate_split_forbids() {
    let output = check(&[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("layers: ok"),
        "{stdout}{}\nThe module graph is checked by `python3 -I scripts/layers/layers.py check`; \
         `... report` prints every forbidden edge with its symbols.",
        String::from_utf8_lossy(&output.stderr),
    );
}

/// The check sees what it is there for: each fixture under
/// `scripts/layers/fixtures/` is a small `src/` with a `low` and a `high`
/// module, which it must pass, or fail with these words. A script that
/// stopped seeing an edge would still pass the real source.
#[test]
fn the_check_fails_on_each_kind_of_dependency_it_forbids() {
    let cases: [(&str, bool, &[&str]); 6] = [
        ("clean", true, &["layers: ok"]),
        (
            "forbidden_edge",
            false,
            &["forbidden module edges in production code:\n  low -> high"],
        ),
        (
            "test_only_edge",
            false,
            &["forbidden module edges in test code only:\n  low -> high"],
        ),
        ("root_reexport", false, &["lib.rs:6: pub use high::g;"]),
        ("root_inline_mod", false, &["lib.rs:6: pub mod inline {"]),
        ("root_item", false, &["lib.rs:6: pub fn h() {}"]),
    ];
    for (fixture, passes, words) in cases {
        let src = format!("scripts/layers/fixtures/{fixture}/src");
        let output = check(&[
            "--src",
            &src,
            "--layers",
            "scripts/layers/fixtures/layers.json",
        ]);
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.success(), passes, "{fixture}:\n{said}");
        if !passes {
            assert_eq!(output.status.code(), Some(1), "{fixture}:\n{said}");
        }
        for word in words {
            assert!(
                said.contains(word),
                "{fixture} does not say {word:?}:\n{said}"
            );
        }
    }
}
