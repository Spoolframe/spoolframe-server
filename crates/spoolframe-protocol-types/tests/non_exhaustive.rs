//! Every public enum with a `#[serde(other)]` catch-all, which an older
//! reader decodes a newer variant into, is `#[non_exhaustive]` (0.21).
//! Rust code of another crate that matches one then has a `_ =>` arm
//! already, so a variant added later breaks no build, and can ship in a
//! patch release. spoolframe-protocol checks its message enums the same
//! way.
//!
//! The source is read as text: an enum added without the attribute fails
//! here, naming its file and line.
#![allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]

use std::path::{Path, PathBuf};

/// A public enum as the source declares it.
struct Declared {
    file: PathBuf,
    line: usize,
    name: String,
    non_exhaustive: bool,
    catch_all: bool,
}

fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        // A test module's enums are the old shapes it reads, not the
        // crate's.
        if path.file_stem().is_some_and(|s| s == "tests") {
            continue;
        }
        if path.is_dir() {
            sources(&path, found);
        } else if path.extension().is_some_and(|e| e == "rs") {
            found.push(path);
        }
    }
}

/// `line` without a `//` comment. Good enough for this crate's source:
/// no string in an enum's body holds `//` or a brace.
fn code(line: &str) -> &str {
    line.split_once("//").map_or(line, |(code, _)| code)
}

/// Each `pub enum` of `text`: the attributes above it, back to the item
/// before, and whether its body has a `#[serde(other)]`.
fn enums(file: &Path, text: &str) -> Vec<Declared> {
    let lines: Vec<&str> = text.lines().collect();
    let mut declared = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        let Some(rest) = line.trim_start().strip_prefix("pub enum ") else {
            continue;
        };
        let name: String = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        let above = lines[..at]
            .iter()
            .rev()
            .take_while(|l| {
                let l = l.trim();
                !(l.is_empty() || l.ends_with('}') || l.ends_with(';'))
            })
            .any(|l| l.contains("#[non_exhaustive]"));
        let mut depth = 0usize;
        let mut opened = false;
        let mut catch_all = false;
        for body in &lines[at..] {
            catch_all |= body.contains("#[serde(other)]");
            for c in code(body).chars() {
                match c {
                    '{' => {
                        depth += 1;
                        opened = true;
                    }
                    '}' => depth -= 1,
                    _ => {}
                }
            }
            if opened && depth == 0 {
                break;
            }
        }
        declared.push(Declared {
            file: file.to_owned(),
            line: at + 1,
            name,
            non_exhaustive: above,
            catch_all,
        });
    }
    declared
}

fn declared() -> Vec<Declared> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    sources(&src, &mut files);
    files.sort();
    files
        .iter()
        .flat_map(|file| enums(file, &std::fs::read_to_string(file).unwrap()))
        .collect()
}

#[test]
fn every_public_enum_with_a_catch_all_is_non_exhaustive() {
    let declared = declared();
    let missing: Vec<String> = declared
        .iter()
        .filter(|e| e.catch_all)
        .filter(|e| !e.non_exhaustive)
        .map(|e| format!("{}:{} {}", e.file.display(), e.line, e.name))
        .collect();
    assert!(missing.is_empty(), "not #[non_exhaustive]: {missing:#?}");
}

/// The scan finds what it checks: the catch-alls.
#[test]
fn the_scan_finds_the_catch_alls() {
    let catch_alls = declared().iter().filter(|e| e.catch_all).count();
    assert!(catch_alls >= 30, "only {catch_alls} enums with a catch-all");
}
