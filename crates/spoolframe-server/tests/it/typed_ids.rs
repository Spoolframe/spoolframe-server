//! No new stringly-typed id (0.22). An endpoint key, a server id, a user,
//! an item or a token that travels as `String` or `&str` can be swapped for
//! any other string without the compiler noticing; a newtype per identity
//! stops that.
//!
//! The source of the crates that carry ids across a boundary is read with
//! `syn`: protocol-types, protocol, the client SDK, the kernel's `store/`
//! and peering. A `pub` field (of a struct, or of a variant of a `pub`
//! enum), a parameter of a `pub fn` or of a `pub` type's `pub fn`, or a
//! parameter of a `pub` trait's method is an offender when its name is an
//! id's (`id`, `ids`, `*_id`, `*_ids`, `*_endpoint`, or one of
//! [`ID_NAMES`]) and its type is a plain string or key ([`STRINGLY`], a
//! `String` named by its path too). `#[cfg(test)]` code is left out;
//! `#[cfg(not(test))]` code is not.
//!
//! What it does not see, by design: an item that is not `pub` (a crate's
//! own helpers), a tuple field, a string inside another type
//! (`HashMap<String, _>`, `Arc<str>`) or behind an alias, and an id under
//! a name that is not an id's. It keeps the public surface from growing
//! new stringly ids; review covers the rest.
//!
//! The offenders of today are listed in `typed-ids.allow`, one
//! `crate:file:Owner.name` per line. The list only shrinks: a new offender
//! fails the test, and so does an entry that no longer matches one, so a
//! stage that types a field must drop its line too.
//!
//! clippy's `disallowed-types` cannot name a field or a parameter, so it
//! does not fit this.
//!
//! A second test keeps an endpoint key from being read from text past the
//! edges that take it as text ([`KEY_EDGES`]): everywhere else it is an
//! `EndpointKey` or an `EndpointId` already. clippy's `disallowed-methods`
//! cannot name `FromStr::from_str` of one type only, so this reads the
//! source too.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use quote::ToTokens;
use syn::{Attribute, Fields, FnArg, ImplItem, Item, Pat, Visibility};

/// The names that are an id's, besides `id`, `ids` and the `_id`/`_ids`
/// suffixes.
const ID_NAMES: &[&str] = &[
    "endpoint",
    "server",
    "user",
    "item",
    "library",
    "device",
    "origin",
    "peer",
    "principal",
    "scope",
    "token",
    "handle",
    "download",
    "from",
];

/// The types an id must not have, as `quote` prints them with the spaces
/// and lifetimes taken out.
const STRINGLY: &[&str] = &[
    "String",
    "&str",
    "&String",
    "Option<String>",
    "Option<&str>",
    "Vec<String>",
    "&[String]",
    "[u8;32]",
    "&[u8;32]",
    "Option<[u8;32]>",
];

/// The directories read, each as `(crate, directory under crates/)`.
const SCANNED: &[(&str, &str)] = &[
    ("spoolframe-protocol-types", "spoolframe-protocol-types/src"),
    ("spoolframe-protocol", "spoolframe-protocol/src"),
    ("spoolframe-client-sdk", "spoolframe-client-sdk/src"),
    ("spoolframe-kernel", "spoolframe-kernel/src/store"),
    ("spoolframe-peering", "spoolframe-peering/src"),
];

fn crates_dir() -> PathBuf {
    let manifest = std::env::var_os("CARGO_MANIFEST_DIR")
        .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from);
    manifest.join("..")
}

fn allow_file() -> PathBuf {
    crates_dir().join("spoolframe-server/tests/it/typed-ids.allow")
}

fn is_id_name(name: &str) -> bool {
    let name = name.trim_start_matches("r#");
    name == "id"
        || name == "ids"
        || name.ends_with("_id")
        || name.ends_with("_ids")
        || name.ends_with("_endpoint")
        || ID_NAMES.contains(&name)
}

/// `ty` as `quote` prints it, without spaces or lifetimes, so `& 'a str`
/// and `&str` compare equal.
fn normalized(ty: &syn::Type) -> String {
    let printed = ty.to_token_stream().to_string();
    let mut out = String::new();
    let mut chars = printed.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\'' {
            while chars
                .peek()
                .is_some_and(|c| c.is_alphanumeric() || *c == '_')
            {
                chars.next();
            }
        } else if !c.is_whitespace() {
            out.push(c);
        }
    }
    out
}

fn is_stringly(ty: &syn::Type) -> bool {
    // `String` by its path is `String`.
    let ty = normalized(ty)
        .replace("::std::string::String", "String")
        .replace("std::string::String", "String")
        .replace("alloc::string::String", "String");
    STRINGLY.contains(&ty.as_str())
}

/// Whether a `cfg` predicate holds only in tests: `test`, or an `all`
/// with `test` in it. `not(test)`, and an `any`, hold outside tests too.
fn test_only_predicate(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::Path(path) => path.is_ident("test"),
        syn::Meta::List(list) if list.path.is_ident("all") => list
            .parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            )
            .is_ok_and(|all| all.iter().any(test_only_predicate)),
        _ => false,
    }
}

fn is_test_only(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("cfg")
            && a.parse_args::<syn::Meta>()
                .is_ok_and(|predicate| test_only_predicate(&predicate))
    })
}

fn is_pub(vis: &Visibility) -> bool {
    matches!(vis, Visibility::Public(_))
}

/// Collects the offenders of one file.
struct Scan<'a> {
    prefix: &'a str,
    found: Vec<String>,
}

impl Scan<'_> {
    fn offender(&mut self, owner: &str, name: &str) {
        self.found.push(format!("{}:{owner}.{name}", self.prefix));
    }

    fn fields(&mut self, owner: &str, fields: &Fields, all_public: bool) {
        let Fields::Named(named) = fields else {
            return;
        };
        for field in &named.named {
            if is_test_only(&field.attrs) || !(all_public || is_pub(&field.vis)) {
                continue;
            }
            let Some(ident) = &field.ident else { continue };
            let name = ident.to_string();
            if is_id_name(&name) && is_stringly(&field.ty) {
                self.offender(owner, name.trim_start_matches("r#"));
            }
        }
    }

    fn signature(&mut self, owner: &str, sig: &syn::Signature) {
        for input in &sig.inputs {
            let FnArg::Typed(arg) = input else { continue };
            let Pat::Ident(pat) = &*arg.pat else { continue };
            let name = pat.ident.to_string();
            if is_id_name(&name) && is_stringly(&arg.ty) {
                self.offender(owner, name.trim_start_matches("r#"));
            }
        }
    }

    fn items(&mut self, items: &[Item]) {
        for item in items {
            match item {
                Item::Struct(s) if !is_test_only(&s.attrs) => {
                    self.fields(&s.ident.to_string(), &s.fields, false);
                }
                Item::Enum(e) if is_pub(&e.vis) && !is_test_only(&e.attrs) => {
                    for variant in &e.variants {
                        let owner = format!("{}::{}", e.ident, variant.ident);
                        self.fields(&owner, &variant.fields, true);
                    }
                }
                Item::Fn(f) if is_pub(&f.vis) && !is_test_only(&f.attrs) => {
                    self.signature(&f.sig.ident.to_string(), &f.sig);
                }
                Item::Trait(t) if is_pub(&t.vis) && !is_test_only(&t.attrs) => {
                    for member in &t.items {
                        if let syn::TraitItem::Fn(f) = member
                            && !is_test_only(&f.attrs)
                        {
                            let owner = format!("{}::{}", t.ident, f.sig.ident);
                            self.signature(&owner, &f.sig);
                        }
                    }
                }
                // A trait's impl has the trait's signatures, offending in
                // the trait if anywhere.
                Item::Impl(i) if i.trait_.is_none() && !is_test_only(&i.attrs) => {
                    let ty = normalized(&i.self_ty);
                    let ty = ty.split('<').next().unwrap_or(&ty);
                    for member in &i.items {
                        if let ImplItem::Fn(f) = member
                            && is_pub(&f.vis)
                            && !is_test_only(&f.attrs)
                        {
                            let owner = format!("{ty}::{}", f.sig.ident);
                            self.signature(&owner, &f.sig);
                        }
                    }
                }
                Item::Mod(m) if !is_test_only(&m.attrs) => {
                    if let Some((_, inner)) = &m.content {
                        self.items(inner);
                    }
                }
                _ => {}
            }
        }
    }
}

/// The offenders of `source`, each as `prefix:Owner.name`.
fn offenders(prefix: &str, source: &str) -> Vec<String> {
    let file = syn::parse_file(source).unwrap_or_else(|e| panic!("{prefix}: {e}"));
    let mut scan = Scan {
        prefix,
        found: Vec::new(),
    };
    scan.items(&file.items);
    scan.found
}

fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
        let path = entry.unwrap().path();
        // A `tests.rs` module, the SDK's `test_fixtures.rs` and peering's
        // `test_pairs.rs` are test code (`#[cfg(test)] mod tests;`, or
        // built for `test-support` only).
        if path
            .file_stem()
            .is_some_and(|s| s == "tests" || s == "test_fixtures" || s == "test_pairs")
        {
            continue;
        }
        if path.is_dir() {
            sources(&path, found);
        } else if path.extension().is_some_and(|e| e == "rs") {
            found.push(path);
        }
    }
}

fn every_offender() -> BTreeSet<String> {
    let root = crates_dir();
    let mut all = BTreeSet::new();
    for (krate, dir) in SCANNED {
        let crate_dir = root.join(krate);
        let mut files = Vec::new();
        sources(&root.join(dir), &mut files);
        for file in files {
            let rel = file.strip_prefix(&crate_dir).unwrap().to_string_lossy();
            let prefix = format!("{krate}:{rel}");
            let text = std::fs::read_to_string(&file).unwrap();
            all.extend(offenders(&prefix, &text));
        }
    }
    all
}

fn allowed() -> BTreeSet<String> {
    let path = allow_file();
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

#[test]
fn no_id_gains_a_stringly_type_and_the_allowlist_only_shrinks() {
    let found = every_offender();
    let allowed = allowed();
    let new: Vec<_> = found.difference(&allowed).collect();
    let stale: Vec<_> = allowed.difference(&found).collect();
    assert!(
        new.is_empty() && stale.is_empty(),
        "stringly-typed ids not in typed-ids.allow (give each a newtype, \
         parsed once at the edge):\n  {}\n\
         typed-ids.allow entries that no longer match (delete them):\n  {}",
        new.iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n  "),
        stale
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n  "),
    );
}

/// The scan sees what it is there for: a fixture with one offender of each
/// kind, next to the shapes it must let through.
#[test]
fn the_scan_finds_each_kind_of_stringly_id() {
    let source = r#"
        pub struct Wire {
            pub server_id: String,
            pub endpoint: Option<String>,
            pub key: [u8; 32],
            pub origin_id: [u8; 32],
            pub user_id: UserId,
            private_id: String,
            pub title: String,
        }
        pub enum Message {
            Revoke { id: String },
            Typed { item: MediaId },
        }
        enum Private {
            Revoke { id: String },
        }
        pub fn lookup<'a>(peer: &'a str, count: usize) {}
        fn private(peer: &str) {}
        impl Store {
            pub fn tokens(&self, scope: &str, ids: Vec<String>) {}
            fn hidden(&self, token: &str) {}
        }
        impl Trait for Store {
            fn by(&self, user: &str) {}
        }
        pub trait Fetch {
            fn fetch(&self, id: &str);
            fn named(&self, user_id: std::string::String);
        }
        trait Hidden {
            fn fetch(&self, id: &str);
        }
        pub struct Pathed { pub peer_id: ::std::string::String }
        #[cfg(not(test))]
        pub fn live(server: &str) {}
        #[cfg(all(test, feature = "x"))]
        pub fn tested(server: &str) {}
        pub struct Asked { pub client_endpoint: String, pub from: Option<String> }
        #[cfg(test)]
        mod tests {
            pub struct Fixture { pub user_id: String }
        }
    "#;
    let found: BTreeSet<String> = offenders("c:f.rs", source).into_iter().collect();
    // Not `Wire.key` (not an id's name) nor `Wire.title`: the name and
    // the type together make an offender.
    let expected: BTreeSet<String> = [
        "c:f.rs:Wire.server_id",
        "c:f.rs:Wire.endpoint",
        "c:f.rs:Wire.origin_id",
        "c:f.rs:Message::Revoke.id",
        "c:f.rs:lookup.peer",
        "c:f.rs:Store::tokens.scope",
        "c:f.rs:Store::tokens.ids",
        "c:f.rs:Fetch::fetch.id",
        "c:f.rs:Fetch::named.user_id",
        "c:f.rs:Pathed.peer_id",
        "c:f.rs:live.server",
        "c:f.rs:Asked.client_endpoint",
        "c:f.rs:Asked.from",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    assert_eq!(found, expected);
}

/// The places that read an endpoint key from text, each with why the text
/// reaches it: `(file under crates/, uses)`. A new one fails
/// [`an_endpoint_key_is_read_from_text_only_at_an_edge`]; parse with
/// `spoolframe_client_sdk::parse_server_key` (in the SDK) or into
/// `EndpointKey`, at the edge, instead.
const KEY_EDGES: &[(&str, usize)] = &[
    // parse_server_key: the SDK's one reading of a server's key as text.
    ("spoolframe-client-sdk/src/client.rs", 1),
    // The FFI's fingerprint of a key an app passes as text.
    ("spoolframe-client-ffi/src/lib.rs", 1),
    ("spoolframe-client-ffi/src/portable.rs", 1),
    // Links, a DNS record and a phone's paired servers: hex in either
    // case (`EndpointKey::from_hex`), as they were read before.
    ("spoolframe-client-sdk/src/app_links.rs", 1),
    ("spoolframe-protocol-types/src/device_sign_in.rs", 1),
    ("spoolframe-protocol-types/src/dns_record.rs", 1),
    ("spoolframe-protocol-types/src/invite.rs", 1),
    ("spoolframe-protocol/src/pairing.rs", 1),
    // A key's SQLite column, read as any text a store kept for one.
    ("spoolframe-protocol-types/src/sqlx_types.rs", 1),
    // On-disk names: the download directories, and a saved server's row
    // checked for an unusable key before it is left out.
    ("spoolframe-client-sdk/src/downloads/store.rs", 2),
    ("spoolframe-client-sdk/src/servers.rs", 1),
    // The wire's device and endpoint fields stay text, so that a bad one
    // gets its own reply (InvalidDevice, Invalid, NotFound, a stranger's
    // tier, no connection matched) in its old order, and not a message
    // that does not decode.
    ("spoolframe-alpn-client1/src/events.rs", 1),
    ("spoolframe-peering/src/federation/tokens.rs", 1),
    ("spoolframe-peering/src/relay_access.rs", 2),
    ("spoolframe-runtime/src/admin.rs", 1),
    ("spoolframe-services/src/session/account.rs", 1),
    ("spoolframe-services/src/session/approvals.rs", 1),
];

/// How many times `source`, its test code left out, reads an endpoint key
/// from text: iroh's `EndpointId`/`PublicKey`, or `EndpointKey`, by
/// `from_str`, `from_hex` or a turbofish `parse`, by any path.
/// `let id: EndpointKey = text.parse()` names the type away from the call
/// and is not seen.
fn key_parses(source: &str) -> usize {
    let mut file = syn::parse_file(source).expect("a source file parses");
    file.items.retain(|item| !item_is_test_only(item));
    let code: String = file
        .to_token_stream()
        .to_string()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    ["EndpointId", "PublicKey", "EndpointKey"]
        .iter()
        .flat_map(|ty| {
            [
                format!("{ty}::from_str("),
                format!("{ty}::from_hex("),
                format!("{ty}>()"),
            ]
        })
        .map(|form| {
            if form.ends_with(">()") {
                // `parse::<…::Ty>()`, whatever the path.
                code.match_indices(&form)
                    .filter(|(at, _)| {
                        code[..*at].rfind("parse::<").is_some_and(|p| {
                            code[p + "parse::<".len()..*at]
                                .chars()
                                .all(|c| c.is_alphanumeric() || c == '_' || c == ':')
                        })
                    })
                    .count()
            } else {
                code.matches(&form).count()
            }
        })
        .sum()
}

/// Whether `item` is test code: `#[cfg(test)]` on it.
fn item_is_test_only(item: &Item) -> bool {
    let attrs = match item {
        Item::Mod(m) => &m.attrs,
        Item::Fn(f) => &f.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Use(u) => &u.attrs,
        Item::Struct(s) => &s.attrs,
        Item::Const(c) => &c.attrs,
        _ => return false,
    };
    is_test_only(attrs)
}

#[test]
fn an_endpoint_key_is_read_from_text_only_at_an_edge() {
    let root = crates_dir();
    let mut found = BTreeSet::new();
    for entry in std::fs::read_dir(&root).unwrap() {
        let src = entry.unwrap().path().join("src");
        if !src.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        sources(&src, &mut files);
        for file in files {
            // A `*_tests.rs` module is test code too.
            if file
                .file_stem()
                .is_some_and(|s| s.to_string_lossy().ends_with("_tests"))
            {
                continue;
            }
            let uses = key_parses(&std::fs::read_to_string(&file).unwrap());
            if uses > 0 {
                let rel = file.strip_prefix(&root).unwrap().to_string_lossy();
                found.insert((rel.into_owned(), uses));
            }
        }
    }
    let edges: BTreeSet<(String, usize)> = KEY_EDGES
        .iter()
        .map(|(file, uses)| ((*file).to_owned(), *uses))
        .collect();
    assert_eq!(
        found, edges,
        "an endpoint key read from text outside KEY_EDGES (parse it into \
         `EndpointKey` at the edge), or an edge that no longer reads one"
    );
}

#[test]
fn the_key_scan_sees_each_way_to_parse_one() {
    let source = r#"
        fn read(text: &str) {
            let a = EndpointId::from_str(text);
            let b = text.parse::<EndpointId>();
            let c = text.parse::<iroh::EndpointId>();
            let d = iroh::PublicKey::from_str(text);
            let e = text.parse::<PublicKey>();
            let f = EndpointKey::from_str(text);
            let g = text.parse::<spoolframe_protocol::EndpointKey>();
            let h = EndpointKey::from_hex(text);
            let i: EndpointKey = text.parse().unwrap();
        }
        #[cfg(test)]
        mod tests {
            fn t() { let k = "x".parse::<EndpointKey>(); }
        }
    "#;
    assert_eq!(key_parses(source), 8);
}
