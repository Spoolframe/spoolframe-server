//! The ratchet of RFC-016: while the library is split into crates, no
//! module gains a dependency that the split would have to cut again.
//!
//! `scripts/layers/layers.json` assigns each top-level module of `src/` to
//! the crate it moves to. `scripts/layers/layers.py check` builds the
//! module graph of the real source, production and test code apart, and
//! fails on any forbidden edge: a module naming one of a crate above its
//! own, or of its sibling handler. None is left, so the crates can be cut
//! along the assignment. lib.rs may only declare modules: a path through
//! the crate root names none, so the check refuses one. The crates already
//! cut (`crates/spoolframe-kernel`, ...) are read with `src/` as one graph,
//! and each module's file must be in its crate's directory.
//!
//! The script is Python because it reads the source as text and has to
//! run before any of the crates exist; `python3` is in the devenv shell.
//!
//! Once a crate is cut, Cargo keeps its modules from naming a crate it
//! does not depend on; what keeps the manifests in order is the last test
//! here: from `cargo metadata`, no server crate depends, dev-dependencies
//! included, on one above it or on its sibling handler.

use std::path::PathBuf;
use std::process::Command;

use cargo_metadata::{DependencyKind, MetadataCommand};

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

/// The same for a library already split: each fixture holds a
/// `spoolframe-server/src` and the `spoolframe-low/src` of a crate cut
/// from it, read together. A module may be named through the cut crate's
/// own name too, and each module's file must be in its crate's directory.
#[test]
fn the_check_reads_the_crates_already_cut_with_the_server() {
    let cases: [(&str, bool, &[&str]); 5] = [
        ("split", true, &["layers: ok"]),
        (
            "split_extern_edge",
            false,
            &["forbidden module edges in production code:\n  low -> high"],
        ),
        // `::spoolframe_high::high::g()`: an absolute path is a path too.
        (
            "split_extern_absolute",
            false,
            &["forbidden module edges in production code:\n  low -> high"],
        ),
        // `low` cut, but one of its files still in the server.
        (
            "split_partial",
            false,
            &["low is in spoolframe-server, and its crate is cut: spoolframe-low"],
        ),
        (
            "split_misplaced",
            false,
            &[
                "high is in spoolframe-low, and layers.json gives it to high",
                "low is in spoolframe-server, and its crate is cut: spoolframe-low",
            ],
        ),
    ];
    for (fixture, passes, words) in cases {
        let server = format!("scripts/layers/fixtures/{fixture}/spoolframe-server/src");
        let low = format!("scripts/layers/fixtures/{fixture}/spoolframe-low/src");
        let output = check(&[
            "--src",
            &server,
            "--src",
            &low,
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

/// `allowed`, the list of forbidden edges let through, is gone with the
/// last of them (RFC-016 step 9): a layering that still has one is
/// refused, not read with its exceptions ignored.
#[test]
fn a_layering_with_an_allowed_list_is_refused() {
    let output = check(&[
        "--src",
        "scripts/layers/fixtures/clean/src",
        "--layers",
        "scripts/layers/fixtures/layers_allowed.json",
    ]);
    let said = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{said}");
    assert!(said.contains("`allowed` is gone"), "{said}");
}

/// The server's crates, lowest first, and the pairs of siblings, as
/// layers.json orders them.
struct Split {
    order: Vec<String>,
    siblings: Vec<(String, String)>,
}

impl Split {
    fn read() -> Self {
        let path = workspace().join("scripts/layers/layers.json");
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("could not read {}: {e}", path.display()));
        let json: serde_json::Value = serde_json::from_str(&text).expect("layers.json is JSON");
        let names = |value: &serde_json::Value| -> Vec<String> {
            value
                .as_array()
                .expect("layers.json lists names")
                .iter()
                .map(|v| v.as_str().expect("a name is a string").to_owned())
                .collect()
        };
        let siblings = json["siblings"]
            .as_array()
            .expect("layers.json has `siblings`")
            .iter()
            .map(|pair| {
                let pair = names(pair);
                (pair[0].clone(), pair[1].clone())
            })
            .collect();
        Self {
            order: names(&json["order"]),
            siblings,
        }
    }

    /// Where `package` stands: `spoolframe-<crate>` at its crate's place,
    /// spoolframe-server (the binary and the re-exports) above them all.
    /// None for a package outside the split (the protocol, the SDK).
    fn rank(&self, package: &str) -> Option<usize> {
        if package == "spoolframe-server" {
            return Some(self.order.len());
        }
        let key = package.strip_prefix("spoolframe-")?;
        self.order.iter().position(|c| c == key)
    }

    fn siblings(&self, a: &str, b: &str) -> bool {
        let (Some(a), Some(b)) = (a.strip_prefix("spoolframe-"), b.strip_prefix("spoolframe-"))
        else {
            return false;
        };
        self.siblings
            .iter()
            .any(|(x, y)| (x == a && y == b) || (x == b && y == a))
    }

    /// Each dependency `(from, to, kind)` of a server crate on one above
    /// it or on its sibling, one line each. A crate's dev-dependency on
    /// itself (for its `test-support` feature) is no edge.
    fn problems(&self, deps: &[(String, String, String)]) -> Vec<String> {
        let mut found = Vec::new();
        for (from, to, kind) in deps {
            let (Some(a), Some(b)) = (self.rank(from), self.rank(to)) else {
                continue;
            };
            if from == to {
                continue;
            }
            if self.siblings(from, to) {
                found.push(format!(
                    "{from} has a {kind} dependency on {to}, its sibling"
                ));
            } else if b > a {
                found.push(format!(
                    "{from} has a {kind} dependency on {to}, a crate above it"
                ));
            }
        }
        found
    }
}

/// Every dependency between the workspace's packages, of every kind:
/// `(from, to, kind)`.
fn workspace_dependencies() -> Vec<(String, String, String)> {
    let metadata = MetadataCommand::new()
        .manifest_path(workspace().join("Cargo.toml"))
        .no_deps()
        .exec()
        .expect("cargo metadata runs on the workspace");
    let mut deps = Vec::new();
    for package in metadata.workspace_packages() {
        for dep in &package.dependencies {
            let kind = match dep.kind {
                DependencyKind::Normal => "normal",
                DependencyKind::Development => "dev",
                DependencyKind::Build => "build",
                _ => "other",
            };
            deps.push((package.name.to_string(), dep.name.clone(), kind.to_owned()));
        }
    }
    deps
}

#[test]
fn no_server_crate_depends_on_one_above_it_or_on_its_sibling() {
    let split = Split::read();
    let deps = workspace_dependencies();
    // The check is not empty: the re-exports depend on every crate cut.
    let cut: Vec<&String> = split
        .order
        .iter()
        .filter(|c| workspace().join(format!("crates/spoolframe-{c}")).is_dir())
        .collect();
    assert!(!cut.is_empty(), "no crate of layers.json is cut yet");
    for crate_ in cut {
        let name = format!("spoolframe-{crate_}");
        assert!(
            deps.iter()
                .any(|(from, to, kind)| from == "spoolframe-server"
                    && *to == name
                    && kind == "normal"),
            "spoolframe-server does not depend on {name}, which its re-exports need"
        );
    }
    let found = split.problems(&deps);
    assert!(
        found.is_empty(),
        "the server's crates depend against the order of scripts/layers/layers.json:\n{}",
        found.join("\n")
    );
}

/// The check over `cargo metadata` sees what it is there for.
#[test]
fn a_dependency_up_the_split_or_on_a_sibling_is_caught() {
    let split = Split::read();
    let dep = |from: &str, to: &str, kind: &str| (from.to_owned(), to.to_owned(), kind.to_owned());
    let found = split.problems(&[
        dep("spoolframe-kernel", "spoolframe-session", "dev"),
        dep("spoolframe-kernel", "spoolframe-server", "dev"),
        dep(
            "spoolframe-alpn-client1",
            "spoolframe-http-playback",
            "normal",
        ),
        // Allowed: down the order, on itself, and outside the split.
        dep("spoolframe-session", "spoolframe-kernel", "normal"),
        dep("spoolframe-kernel", "spoolframe-kernel", "dev"),
        dep("spoolframe-kernel", "spoolframe-protocol", "normal"),
        dep("spoolframe-server", "spoolframe-runtime", "normal"),
    ]);
    assert_eq!(
        found,
        [
            "spoolframe-kernel has a dev dependency on spoolframe-session, a crate above it",
            "spoolframe-kernel has a dev dependency on spoolframe-server, a crate above it",
            "spoolframe-alpn-client1 has a normal dependency on spoolframe-http-playback, its sibling",
        ]
    );
}

/// A guarded crate's `clippy.toml` replaces the workspace one rather than
/// adding to it, so it carries a copy of it after the envelope guard's
/// `disallowed-types`: the workspace rules must not lapse in a crate.
#[test]
fn a_guarded_crates_clippy_toml_carries_the_workspace_rules() {
    let root = workspace();
    let workspace_rules = std::fs::read_to_string(root.join("clippy.toml")).unwrap();
    for krate in ["kernel", "session", "library", "vod", "bulk", "services"] {
        let path = root.join(format!("crates/spoolframe-{krate}/clippy.toml"));
        let own = std::fs::read_to_string(&path).unwrap();
        assert!(
            own.starts_with("# The disallowed-types list below is the envelope guard"),
            "{} lost its envelope guard",
            path.display()
        );
        assert!(
            own.ends_with(&workspace_rules),
            "{} no longer ends with the workspace clippy.toml: copy it again",
            path.display()
        );
        // The guard's own list, before the copy: every type of the
        // envelope, not only its heading.
        let guard = &own[..own.len() - workspace_rules.len()];
        let list = guard
            .split_once("disallowed-types = [")
            .and_then(|(_, rest)| rest.split_once("\n]"))
            .map(|(list, _)| list)
            .unwrap_or_else(|| panic!("{} has no disallowed-types list", path.display()));
        for envelope in ENVELOPE {
            assert!(
                list.contains(&format!("{{ path = \"{envelope}\",")),
                "{} no longer disallows {envelope}",
                path.display()
            );
        }
    }
}

/// The client/1 wire envelope's types, which only the protocol adapters
/// name (RFC-016).
const ENVELOPE: [&str; 8] = [
    "spoolframe_protocol::messages::Request",
    "spoolframe_protocol::messages::Reply",
    "spoolframe_protocol::messages::Response",
    "spoolframe_protocol::messages::Event",
    "spoolframe_protocol::messages::Hello",
    "spoolframe_protocol::messages::Error",
    "spoolframe_protocol::rpc::RpcRequest",
    "spoolframe_protocol::rpc::RpcReply",
];
