#!/usr/bin/env python3
"""The module graph of spoolframe-server's library, and the ratchet over it.

RFC-016 splits crates/spoolframe-server into crates. Cargo allows no cycle
between crates, so a module may name only modules of its own future crate
or of a crate below it. `layers.json` (next to this file) says which crate
each top-level module goes to, in what order, and which forbidden edges
exist today: those are the work still to do, and the list only shrinks.

    python3 -I scripts/layers/layers.py check    # the ratchet (tests/it/layering.rs)
    python3 -I scripts/layers/layers.py report   # cycles, crate sizes, every forbidden edge
    python3 -I scripts/layers/layers.py graph    # the module graph as JSON
          [--src DIR] [--layers FILE] [--with-tests]

Only the standard library is used, and the script runs isolated (`-I`), so
nothing on the machine can change what it reports.

Method (RFC-016 §1.1):

- A top-level module is the first path segment under `src/`. A
  `#[path = "x.rs"] mod name;` in a top-level file F makes x.rs the module
  F::name, so `admin_catalog.rs` is part of `admin`. `admin_cli.rs` belongs to
  the binary (`main.rs`), as do `lib.rs` and `main.rs` themselves, which are
  not modules of any crate.
- Comments, strings and char literals are blanked first, so a path in a doc
  comment or a log line is no edge.
- Production code drops test code: `tests` directories and files,
  `*_tests.rs`, `test_support`, `test_holds`, files reached through
  `#[cfg(test)] mod x;` and inline `#[cfg(test)] mod x { .. }` blocks. The
  test graph keeps all of it, to find edges that exist only in tests: those
  block a crate's unit tests, not its build.
- An edge A -> B is any path `crate::B..` in A, a `super::` chain that
  climbs to the crate root (an inline `mod x { .. }` adds one level to
  climb), each member of a `use crate::{..}` group, and `B::sym` after
  `use crate::B;` (or `as C`). Each edge keeps the symbols named after B,
  their kind, and where the first use of each is.
- Not followed: paths built by macros, and `use` aliases of a type. A glob
  import counts once.
- lib.rs may only declare file modules (`mod x;`, with attributes) and
  re-export other crates. `crate::f` for an item there, a re-export of a
  module's (`pub use high::f;`) or an inline `mod x { .. }` names no module,
  so its edge would go unseen: `check` rejects them instead. main.rs is the
  binary's root and is not read.
"""
import argparse
import json
import os
import re
import sys
from collections import defaultdict

HERE = os.path.dirname(os.path.abspath(__file__))
DEFAULT_SRC = os.path.normpath(os.path.join(HERE, "..", "..", "crates", "spoolframe-server", "src"))
DEFAULT_LAYERS = os.path.join(HERE, "layers.json")

# The two roots that are no module of the library: edges from them are not
# checked (main.rs is the binary, lib.rs only declares the modules).
LIB, MAIN = "(lib)", "(main)"


# ---------------------------------------------------------------- lexing


def blank(src):
    """`src` with comments, strings and char literals replaced by spaces.

    Newlines are kept, so line numbers and offsets stay those of the file.
    Lifetimes (`'a`) are not char literals: a char literal closes within a
    few characters, a lifetime never does.
    """
    out = []
    i, n = 0, len(src)
    while i < n:
        c = src[i]
        two = src[i:i + 2]
        if two == "//":
            j = src.find("\n", i)
            j = n if j < 0 else j
            out.append(" " * (j - i))
            i = j
        elif two == "/*":
            # Rust block comments nest.
            depth, j = 1, i + 2
            while j < n and depth:
                if src[j:j + 2] == "/*":
                    depth += 1
                    j += 2
                elif src[j:j + 2] == "*/":
                    depth -= 1
                    j += 2
                else:
                    j += 1
            out.append(_spaces(src[i:j]))
            i = j
        elif c == '"' or (c in "rb" and _starts_string(src, i)):
            raw = re.match(r'b?r(#*)"', src[i:i + 12])
            if raw:
                hashes = raw.group(1)
                end = src.find('"' + hashes, i + raw.end())
                j = n if end < 0 else end + 1 + len(hashes)
            else:
                j = i + (2 if c == "b" else 1)
                while j < n and src[j] != '"':
                    j += 2 if src[j] == "\\" else 1
                j += 1
            out.append(_spaces(src[i:j]))
            i = j
        elif c == "'":
            char = re.match(r"'(?:\\.[^']*|[^'\\])'", src[i:i + 12])
            if char:
                out.append(" " * char.end())
                i += char.end()
            else:
                out.append(c)
                i += 1
        else:
            out.append(c)
            i += 1
    return "".join(out)


def _starts_string(src, i):
    """Whether `r"`, `r#"`, `b"` or `br"` begins at `i`, not inside a name."""
    if i > 0 and (src[i - 1].isalnum() or src[i - 1] == "_"):
        return False
    return re.match(r'(?:b?r#*"|b")', src[i:i + 12]) is not None


def _spaces(text):
    return "".join(ch if ch == "\n" else " " for ch in text)


def _block_end(code, start):
    """The offset just past the `}` closing the block whose body begins at `start`."""
    depth, j = 1, start
    while j < len(code) and depth:
        depth += code[j] == "{"
        depth -= code[j] == "}"
        j += 1
    return j


CFG_TEST_MOD = re.compile(
    r"#\[cfg\((?:test|any\(\s*test\b[^\]]*)\)\]\s*(?:#\[[^\]]*\]\s*)*"
    r"(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*([;{])"
)


def strip_test_mods(code):
    """`code` without its inline `#[cfg(test)] mod x { .. }` blocks, and the
    names of the `#[cfg(test)] mod x;` it declares (files to drop)."""
    file_mods = []
    while True:
        m = CFG_TEST_MOD.search(code)
        if not m:
            return code, file_mods
        if m.group(2) == ";":
            end = m.end()
            file_mods.append(m.group(1))
        else:
            end = _block_end(code, m.end())
        code = code[:m.start()] + _spaces(code[m.start():end]) + code[end:]


INLINE_MOD = re.compile(r"\bmod\s+\w+\s*\{")


def inline_mod_spans(code):
    """The bodies of inline `mod x { .. }`: inside k of them, a `super::`
    chain needs k more `super`s to reach the crate root."""
    return [(m.end(), _block_end(code, m.end())) for m in INLINE_MOD.finditer(code)]


def depth_at(spans, pos):
    return sum(1 for a, b in spans if a <= pos < b)


def expand_group(body, prefix):
    """The paths, as lists of segments, of a use-tree body `a::{b, c::d}`."""
    paths, parts = [], []
    depth, start = 0, 0
    for k, ch in enumerate(body):
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
        elif ch == "," and depth == 0:
            parts.append(body[start:k])
            start = k + 1
    parts.append(body[start:])
    for p in parts:
        p = p.strip()
        if not p:
            continue
        b = p.find("{")
        if b >= 0:
            head = [s for s in p[:b].strip().rstrip(":").split("::") if s]
            paths += expand_group(p[b + 1:p.rfind("}")], prefix + head)
        else:
            paths.append(prefix + [s.strip() for s in p.split("::") if s.strip()])
    return paths


def classify(rest):
    """The kind and name of the first symbol after a module in a path:
    Type (UpperCamel), CONST, fn (a lower name that ends the path), sub (a
    lower name the path goes on from: a submodule), glob or module."""
    if not rest:
        return "module", "(module)"
    s = rest[0].split(" as ")[0].strip()
    if s == "*":
        return "glob", "*"
    if s == "self":
        return "module", "(module)"
    if len(s) > 1 and re.fullmatch(r"[A-Z][A-Z0-9_]*", s):
        return "CONST", s
    if s[0].isupper():
        return "Type", s
    return ("sub" if len(rest) > 1 else "fn"), s


def strip_attributes(code):
    """`code` with its attributes (`#[..]`, `#![..]`) blanked."""
    out, i = [], 0
    while True:
        m = re.compile(r"#!?\[").search(code, i)
        if not m:
            out.append(code[i:])
            return "".join(out)
        depth, j = 0, m.end() - 1
        while j < len(code):
            depth += code[j] == "["
            depth -= code[j] == "]"
            j += 1
            if depth == 0:
                break
        out.append(code[i:m.start()] + _spaces(code[m.start():j]))
        i = j


ROOT_MOD = re.compile(r"(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*;")
ROOT_USE = re.compile(r"(?:pub(?:\([^)]*\))?\s+)?use\s+(?:::)?(\w+)[^;]*;")


def root_problems(src):
    """What lib.rs holds besides file modules and re-exports of other
    crates, one line each: an item, an inline module or a re-export of a
    module's, which `crate::name` reaches without naming a module."""
    try:
        with open(os.path.join(src, "lib.rs"), encoding="utf-8") as f:
            text = f.read()
    except FileNotFoundError:
        return []
    code = strip_attributes(blank(text))
    local = set(re.findall(r"\bmod\s+(\w+)", code)) | {"crate", "self", "super"}
    lines = text.splitlines()
    found, i = [], 0
    while True:
        m = re.compile(r"\S").search(code, i)
        if not m:
            break
        start = m.start()
        ok = ROOT_MOD.match(code, start)
        use = ROOT_USE.match(code, start)
        if ok or (use and use.group(1) not in local):
            i = (ok or use).end()
            continue
        # The item ends at its `;` or at the end of its first block.
        semi, brace = code.find(";", start), code.find("{", start)
        if brace >= 0 and (semi < 0 or brace < semi):
            i = _block_end(code, brace + 1)
            after = re.compile(r"\s*;").match(code, i)
            i = after.end() if after else i
        else:
            i = len(code) if semi < 0 else semi + 1
        line = code.count("\n", 0, start) + 1
        found.append(f"  lib.rs:{line}: {lines[line - 1].strip()}")
    if not found:
        return []
    return [
        "lib.rs holds more than its file modules:\n"
        + "\n".join(found)
        + "\n  lib.rs may only declare file modules (`mod x;`) and re-export other crates:"
        " no re-exports of its own modules, no inline modules, no other items. `crate::name`"
        " for any of those names no module, so the edge it makes goes unchecked. Put the"
        " item in the module it belongs to and name it by that path."
    ]


# ---------------------------------------------------------------- the graph


def read_sources(src):
    """Every .rs file under `src`, keyed by its path as the module tree sees
    it: `#[path]` modules under their parent, `admin_cli.rs` under main."""
    files = {}
    for root, _dirs, names in os.walk(src):
        for name in names:
            if name.endswith(".rs"):
                path = os.path.join(root, name)
                with open(path, encoding="utf-8") as f:
                    files[os.path.relpath(path, src)] = (os.path.relpath(path, src), f.read())
    for rel, (_, text) in list(files.items()):
        if os.sep in rel:
            continue
        for m in re.finditer(r'#\[path\s*=\s*"([^"]+)"\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;', text):
            if m.group(1) in files:
                files[os.path.join(rel[:-3], m.group(2) + ".rs")] = files.pop(m.group(1))
    if "admin_cli.rs" in files:
        # `mod admin_cli;` in main.rs: part of the binary, not the library.
        files[os.path.join("main", "admin_cli.rs")] = files.pop("admin_cli.rs")
    return files


def top(rel):
    """The top-level module a file belongs to."""
    first = rel.split(os.sep)[0]
    first = first[:-3] if first.endswith(".rs") else first
    return {"lib": LIB, "main": MAIN}.get(first, first)


def is_test_file(parts):
    return (
        "tests" in parts
        or parts[-1].endswith("_tests")
        or parts[0] in ("test_support", "test_holds")
        or parts[-1] == "test_holds"
    )


def code_of(files, with_tests):
    """The blanked code of each file the graph reads. Without tests, test
    files and test modules are gone."""
    if with_tests:
        return {rel: blank(text) for rel, (_, text) in files.items()}
    code, dropped = {}, set()
    for rel, (_, text) in files.items():
        parts = rel[:-3].split(os.sep)
        if is_test_file(parts):
            continue
        stripped, test_mods = strip_test_mods(blank(text))
        code[rel] = stripped
        # Where `mod m;` in this file looks for m.
        if len(parts) == 1:
            base = "" if parts[0] in ("lib", "main") else parts[0]
        elif parts[-1] == "mod":
            base = os.path.dirname(rel)
        else:
            base = rel[:-3]
        for m in test_mods:
            dropped.add(os.path.normpath(os.path.join(base, m + ".rs")))
            dropped.add(os.path.normpath(os.path.join(base, m, "mod.rs")))
            dropped.add(os.path.normpath(os.path.join(base, m)) + os.sep)
    return {
        rel: c
        for rel, c in code.items()
        if rel not in dropped and not any(rel.startswith(d) for d in dropped if d.endswith(os.sep))
    }


class Graph:
    """Modules, their code lines, and edges a -> b -> symbol -> uses."""

    def __init__(self, src, with_tests):
        self.files = read_sources(src)
        self.code = code_of(self.files, with_tests)
        self.lines = defaultdict(int)
        for rel, c in self.code.items():
            self.lines[top(rel)] += sum(1 for ln in c.splitlines() if ln.strip())
        self.modules = sorted({top(r) for r in self.code} - {LIB, MAIN})
        self._modset = set(self.modules)
        # a -> b -> "kind:symbol" -> {"n": uses, "at": "file:line" of the first}
        self.edges = defaultdict(lambda: defaultdict(dict))
        for rel in sorted(self.code):
            self._scan(rel)

    def _add(self, a, segs, rel, pos, code):
        modset = self._modset
        if not segs or segs[0] not in modset or segs[0] == a:
            return None
        kind, sym = classify(segs[1:])
        use = self.edges[a][segs[0]].setdefault(f"{kind}:{sym}", {"n": 0, "at": None})
        use["n"] += 1
        if use["at"] is None:
            use["at"] = f"{self.files[rel][0]}:{code.count(chr(10), 0, pos) + 1}"
        return kind

    def _scan(self, rel):
        a = top(rel)
        code = self.code[rel]
        parts = rel[:-3].split(os.sep)
        if parts[-1] == "mod":
            parts = parts[:-1]
        # How many `super`s climb from this file to the crate root.
        depth = len(parts) - 1 if parts[0] in ("lib", "main") else len(parts)
        root = "spoolframe_server" if a == MAIN else "crate"
        spans = inline_mod_spans(code)
        aliases = {}

        def reaches_root(head, pos):
            return head == root or head.count("super") == depth + depth_at(spans, pos)

        # `use crate::{..}` groups first; each is blanked once read, so the
        # plain-path pass below does not count its head again.
        group = re.compile(r"\buse\s+(" + root + r"|super(?:::super)*)((?:::\w+)*)::\{")
        for m in list(group.finditer(code)):
            if not reaches_root(m.group(1), m.start()):
                continue
            end = _block_end(code, m.end())
            prefix = [x for x in m.group(2).split("::") if x]
            for segs in expand_group(code[m.end():end - 1], prefix):
                segs = [s for s in segs if s]
                if not segs:
                    continue
                alias = None
                if " as " in segs[-1]:
                    segs[-1], alias = [x.strip() for x in segs[-1].split(" as ")]
                if segs[-1] == "self":
                    segs = segs[:-1]
                if self._add(a, segs, rel, m.start(), code) == "module":
                    aliases[alias or segs[0]] = segs[0]
            code = code[:m.start()] + _spaces(code[m.start():end]) + code[end:]

        path = re.compile(r"(?<![\w:])(" + root + r"|super(?:::super)*)::(\w+(?:::\w+|::\*)*)(\s+as\s+\w+)?")
        for m in path.finditer(code):
            if not reaches_root(m.group(1), m.start()):
                continue
            segs = m.group(2).split("::")
            is_use = re.search(r"\buse\s+$", code[max(0, m.start() - 12):m.start()])
            if is_use and len(segs) == 1 and segs[0] in self._modset and segs[0] != a:
                aliases[m.group(3).split()[-1] if m.group(3) else segs[0]] = segs[0]
            self._add(a, segs, rel, m.start(), code)

        # `B::sym` after `use crate::B;`.
        for alias, target in aliases.items():
            if target == a:
                continue
            for m in re.finditer(r"(?<![\w:])" + re.escape(alias) + r"::(\w+(?:::\w+)*)", code):
                self._add(a, [target] + m.group(1).split("::"), rel, m.start(), code)

    def edge_set(self):
        """Every edge a -> b between modules of the library."""
        return {(a, b) for a, bs in self.edges.items() if a not in (LIB, MAIN) for b in bs}

    def symbols(self, a, b):
        """The symbols of a -> b, most used first: (kind:name, uses, first use)."""
        syms = self.edges.get(a, {}).get(b, {})
        return sorted(((k, v["n"], v["at"]) for k, v in syms.items()), key=lambda s: (-s[1], s[0]))

    def definition(self, module, name):
        """Where `module` defines `name`, or what it re-exports it from.

        Returns ("defined", "file:line"), ("re-export", "path"), or None.
        A forbidden edge to a re-export is fixed at the item's real home,
        so the report says which it is (RFC-016 §1.1, fix 4).
        """
        item = re.compile(
            r"\b(?:struct|enum|trait|type|fn|const|static|union|mod|macro_rules!)\s+" + re.escape(name) + r"\b"
        )
        mine = [rel for rel in self.code if top(rel) == module]
        for rel in mine:
            m = item.search(self.code[rel])
            if m:
                return "defined", f"{self.files[rel][0]}:{self.code[rel].count(chr(10), 0, m.start()) + 1}"
        reexport = re.compile(r"\bpub(?:\([^)]*\))?\s+use\s+([^;]*);")
        globs = []
        for rel in mine:
            for m in reexport.finditer(self.code[rel]):
                tree = m.group(1).strip()
                b = tree.find("{")
                paths = expand_group(tree[b + 1:tree.rfind("}")], tree[:b].rstrip(":").split("::")) if b >= 0 else [tree.split("::")]
                for segs in paths:
                    last = segs[-1]
                    real, _, alias = last.partition(" as ")
                    if (alias.strip() or real.strip()) == name:
                        return "re-export", "::".join(segs[:-1] + [real.strip()])
                    if real.strip() == "*":
                        globs.append("::".join(segs))
        if globs:
            # Not defined here and not named by a re-export: it can only
            # come through a glob, as `tracks` re-exports spoolframe-policy.
            return "re-export", " or ".join(globs)
        return None


# ---------------------------------------------------------------- layering


class LayersError(Exception):
    """layers.json does not fit the source: a config error, not an edge."""


class Layers:
    def __init__(self, path):
        with open(path, encoding="utf-8") as f:
            data = json.load(f)
        self.path = path
        self.order = data["order"]
        self.rank = {c: k for k, c in enumerate(self.order)}
        self.crate_of = {}
        for crate, modules in data["crates"].items():
            if crate not in self.rank:
                raise LayersError(f"crate {crate!r} has modules but is not in `order`")
            for m in modules:
                if m in self.crate_of:
                    raise LayersError(f"module {m!r} is in both {self.crate_of[m]!r} and {crate!r}")
                self.crate_of[m] = crate
        self.siblings = {frozenset(p) for p in data.get("siblings", [])}
        self.allowed = {
            kind: [_parse_edge(e["edge"]) for e in data["allowed"][kind]] for kind in ("production", "tests")
        }
        for kind, edges in self.allowed.items():
            seen = set()
            for e in edges:
                if e in seen:
                    raise LayersError(f"allowed.{kind} lists {_fmt(e)} twice")
                seen.add(e)

    def forbidden(self, a, b):
        """Whether module a may not name module b: b's crate is above a's,
        or the two crates are siblings (the two handlers)."""
        ca, cb = self.crate_of.get(a), self.crate_of.get(b)
        if ca is None or cb is None or ca == cb:
            return False
        return self.rank[cb] > self.rank[ca] or frozenset((ca, cb)) in self.siblings

    def why(self, a, b):
        ca, cb = self.crate_of[a], self.crate_of[b]
        if frozenset((ca, cb)) in self.siblings:
            return f"{ca} and {cb} are sibling crates"
        return f"{ca} is below {cb}"


def _parse_edge(text):
    a, sep, b = text.partition(" -> ")
    if not sep or not a.strip() or not b.strip():
        raise LayersError(f"an allowed edge must read `from -> to`, not {text!r}")
    return a.strip(), b.strip()


def _fmt(edge):
    return f"{edge[0]} -> {edge[1]}"


def forbidden_edges(graph, layers):
    return {e for e in graph.edge_set() if layers.forbidden(*e)}


def describe(graph, layers, edge):
    """One line for a forbidden edge: crates, symbols, where each is first used."""
    a, b = edge
    uses = []
    for kind_sym, n, at in graph.symbols(a, b):
        kind, _, sym = kind_sym.partition(":")
        note = ""
        if kind in ("Type", "CONST", "fn", "sub"):
            found = graph.definition(b, sym)
            if found and found[0] == "re-export":
                note = f", a re-export of {found[1]}"
        uses.append(f"{kind} {sym} x{n} at {at}{note}")
    return f"{_fmt(edge)}  ({layers.why(a, b)}): " + "; ".join(uses)


# ---------------------------------------------------------------- commands


def check(src, layers):
    """The ratchet: every forbidden edge is listed, and every listed edge
    still exists. Returns the problems, one paragraph each."""
    prod = Graph(src, with_tests=False)
    tests = Graph(src, with_tests=True)
    problems = root_problems(src)

    known = set(layers.crate_of)
    present = set(prod.modules) | set(tests.modules)
    unassigned = sorted(present - known)
    if unassigned:
        problems.append(
            "modules no crate is assigned in layers.json `crates`: "
            + ", ".join(unassigned)
            + "\n  Add each to the crate it will move to (RFC-016 §2)."
        )
    gone = sorted(known - present)
    if gone:
        problems.append(
            "layers.json `crates` assigns modules that no longer exist: "
            + ", ".join(gone)
            + "\n  Delete them from `crates`."
        )
    if unassigned:
        # The edge checks below would be wrong without every module placed.
        return problems

    in_prod = forbidden_edges(prod, layers)
    in_tests_only = forbidden_edges(tests, layers) - in_prod
    for kind, found, graph in (("production", in_prod, prod), ("tests", in_tests_only, tests)):
        listed = set(layers.allowed[kind])
        new = sorted(found - listed)
        stale = sorted(listed - found)
        where = "production code" if kind == "production" else "test code only"
        if new:
            problems.append(
                f"new forbidden module edges in {where}:\n"
                + "\n".join("  " + describe(graph, layers, e) for e in new)
                + "\n  A module may name only its own crate's modules and those of crates"
                " below it (layers.json `order`; the two handler crates are siblings)."
                " Move the item down, pass the value in, or invert the dependency"
                " (RFC-016 §1.3). Do not list the edge in layers.json: that list only"
                " shrinks."
            )
        if stale:
            problems.append(
                f"edges listed in layers.json `allowed.{kind}` that no longer exist"
                f" in {where}:\n"
                + "\n".join("  " + _fmt(e) for e in stale)
                + f"\n  Good: delete them from `allowed.{kind}`, so they cannot come back."
            )
    return problems


def report(src, layers, out):
    """The cycle, crate sizes, each forbidden edge with its symbols, and
    the crate graph."""
    prod = Graph(src, with_tests=False)
    tests = Graph(src, with_tests=True)
    adj = defaultdict(set)
    for a, b in prod.edge_set():
        adj[a].add(b)
    nrefs = sum(v["n"] for a, bs in prod.edges.items() if a not in (LIB, MAIN) for s in bs.values() for v in s.values())
    print(
        f"modules={len(prod.modules)} code-lines={sum(prod.lines[m] for m in prod.modules)} "
        f"edges={len(prod.edge_set())} refs={nrefs}",
        file=out,
    )
    big = sorted((c for c in sccs(prod.modules, adj) if len(c) > 1), key=len, reverse=True)
    for c in big:
        print(f"cycle of {len(c)} modules, {sum(prod.lines[m] for m in c)} lines: {' '.join(sorted(c))}", file=out)
    unassigned = sorted(set(prod.modules) - set(layers.crate_of))
    if unassigned:
        print("UNASSIGNED:", " ".join(unassigned), file=out)
        return

    print("\ncrate sizes (production code lines):", file=out)
    for c in layers.order:
        ms = [m for m in prod.modules if layers.crate_of.get(m) == c]
        print(f"  {c:14s} modules={len(ms):3d} lines={sum(prod.lines[m] for m in ms):7d}", file=out)

    in_prod = forbidden_edges(prod, layers)
    in_tests_only = forbidden_edges(tests, layers) - in_prod
    print(f"\nforbidden edges in production code: {len(in_prod)}", file=out)
    for e in sorted(in_prod, key=lambda e: (layers.rank[layers.crate_of[e[0]]], e)):
        print("  " + describe(prod, layers, e), file=out)
    print(f"\nforbidden edges in test code only: {len(in_tests_only)}", file=out)
    for e in sorted(in_tests_only, key=lambda e: (layers.rank[layers.crate_of[e[0]]], e)):
        print("  " + describe(tests, layers, e), file=out)

    cadj = defaultdict(set)
    for a, b in prod.edge_set():
        ca, cb = layers.crate_of[a], layers.crate_of[b]
        if ca != cb:
            cadj[ca].add(cb)
    cycles = [sorted(c, key=layers.rank.get) for c in sccs(layers.order, cadj) if len(c) > 1]
    print(f"\ncrate-level cycles: {cycles}", file=out)
    print("\ncrate dependencies:", file=out)
    for c in layers.order:
        print(f"  {c} -> {', '.join(sorted(cadj[c], key=layers.rank.get)) or '-'}", file=out)


def sccs(nodes, adj):
    """Strongly connected components (Tarjan), without recursion."""
    index, low, on, stack, out = {}, {}, set(), [], []
    counter = 0
    for root in nodes:
        if root in index:
            continue
        work = [(root, iter(sorted(adj.get(root, ()))))]
        index[root] = low[root] = counter
        counter += 1
        stack.append(root)
        on.add(root)
        while work:
            v, children = work[-1]
            for w in children:
                if w not in index:
                    index[w] = low[w] = counter
                    counter += 1
                    stack.append(w)
                    on.add(w)
                    work.append((w, iter(sorted(adj.get(w, ())))))
                    break
                if w in on:
                    low[v] = min(low[v], index[w])
            else:
                work.pop()
                if work:
                    low[work[-1][0]] = min(low[work[-1][0]], low[v])
                if low[v] == index[v]:
                    comp = []
                    while True:
                        w = stack.pop()
                        on.discard(w)
                        comp.append(w)
                        if w == v:
                            break
                    out.append(comp)
    return out


def graph_json(src, with_tests, out):
    g = Graph(src, with_tests)
    json.dump(
        {
            "modules": {m: {"lines": g.lines[m]} for m in g.modules},
            "edges": {a: {b: dict(s) for b, s in bs.items()} for a, bs in g.edges.items() if a not in (LIB, MAIN)},
        },
        out,
        indent=1,
        sort_keys=True,
    )
    out.write("\n")


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("command", choices=("check", "report", "graph"))
    parser.add_argument("--src", default=DEFAULT_SRC, help="the library's src/ (default: spoolframe-server's)")
    parser.add_argument("--layers", default=DEFAULT_LAYERS, help="the crate layering (default: layers.json here)")
    parser.add_argument("--with-tests", action="store_true", help="graph: keep test code")
    args = parser.parse_args(argv)
    if not os.path.isdir(args.src):
        print(f"layers: no source directory at {args.src}", file=sys.stderr)
        return 2
    if args.command == "graph":
        graph_json(args.src, args.with_tests, sys.stdout)
        return 0
    try:
        layers = Layers(args.layers)
        if args.command == "report":
            report(args.src, layers, sys.stdout)
            return 0
        problems = check(args.src, layers)
    except (LayersError, KeyError, ValueError) as e:
        print(f"layers: {args.layers} is not valid: {e}", file=sys.stderr)
        return 2
    if problems:
        print(f"layers: the crate layering of RFC-016 is broken ({args.layers}):\n", file=sys.stderr)
        print("\n\n".join(problems), file=sys.stderr)
        return 1
    print(
        f"layers: ok, {len(layers.allowed['production'])} forbidden edges left in production code"
        f" and {len(layers.allowed['tests'])} in tests only, all listed"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
