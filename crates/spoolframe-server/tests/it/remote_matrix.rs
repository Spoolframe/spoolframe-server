//! What a paired server's token's session (P8-04, P8-07) may ask, for
//! every `Request` the protocol has: each scope, its own item and another,
//! with and without a named download, through client/1's `remote_ask`,
//! `remote_sessions::allows` and `reaches_download`. The table is
//! `remote_matrix.txt`, next to this file; a change to what a remote
//! session reaches changes it, and is seen in review.
//!
//! RFC-016 moves these rules (step 3) and then changes their input from
//! the wire `Request` to a protocol-neutral one (step 21). Neither may
//! change an answer: the table is the proof, recorded before either.
//!
//! Every variant is listed in [`samples`]: one the protocol adds fails
//! [`every_request_is_in_the_matrix`] until it is listed, and so is given
//! its row on purpose. `Request` is `#[non_exhaustive]`, so no `match`
//! here can be exhaustive; its source is read as text instead, as
//! `spoolframe-protocol/tests/non_exhaustive.rs` reads it.
//!
//! `REMOTE_MATRIX_BLESS=1` writes the table this build makes.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use spoolframe_protocol::federation::TokenScope;
use spoolframe_protocol::*;
use spoolframe_server::client::remote_ask;
use spoolframe_server::principal::RemoteServerId;
use spoolframe_server::remote_sessions::{
    Reach, RemoteAsk, RemoteSessionUser, allows, reaches_download,
};
use spoolframe_types::MediaId;

use crate::request_samples::{
    assert_every_request_sampled, item, library, name, own, samples, variants,
};

const TABLE: &str = include_str!("remote_matrix.txt");
const FEDERATION: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../spoolframe-protocol-types/src/federation.rs"
));

fn other() -> MediaId {
    item("2")
}

fn user(scope: TokenScope, download: Option<&str>) -> RemoteSessionUser {
    RemoteSessionUser {
        server: RemoteServerId::from(&ServerId::parse("mzxw6ytbojtg633c").unwrap()),
        user: uuid::Uuid::from_u128(8),
        display_name: "Ann".into(),
        peer: "peer".to_owned().into(),
        library: "plex:1".parse().unwrap(),
        item: own(),
        scope,
        proxied: false,
        preferences: None,
        download: download.map(Into::into),
    }
}

/// `I` for [`Reach::Item`], `H` for [`Reach::Held`], `-` refused.
fn cell(reach: Option<Reach>) -> char {
    match reach {
        Some(Reach::Item) => 'I',
        Some(Reach::Held) => 'H',
        None => '-',
    }
}

/// Every scope a token has, one column pair each. `TokenScope` is
/// `#[non_exhaustive]` too: [`every_token_scope_is_in_the_matrix`] holds
/// this list to its declaration.
const SCOPES: [TokenScope; 3] = [TokenScope::Play, TokenScope::Download, TokenScope::Unknown];

/// The sessions of the columns: scope, and the download a token names.
fn columns() -> Vec<(&'static str, RemoteSessionUser)> {
    let mut columns = Vec::new();
    for scope in SCOPES {
        columns.push((scope.name(), user(scope, None)));
        columns.push((scope.name(), user(scope, Some("dl-1"))));
    }
    columns
}

/// A column's heading: the scope, `+dl` when the token names a download.
fn heading(scope: &str, session: &RemoteSessionUser) -> String {
    let named = if session.download.is_some() {
        "+dl"
    } else {
        ""
    };
    format!("{scope}{named}")
}

/// What `session` may ask with `request`, as client/1 asks it: the
/// request named as a remote ask (RFC-016 step 21), then the rule.
fn asks(session: &RemoteSessionUser, request: &Request) -> Option<Reach> {
    remote_ask(request).and_then(|ask| allows(session, &ask))
}

/// The table: a line per variant, a cell per session and item.
fn table() -> String {
    let columns = columns();
    let mut out = String::from(
        "# What a paired server's token's session may ask (tests/it/remote_matrix.rs).\n\
         # I: allowed, held to where the item is now (Reach::Item); H: allowed, checked where\n\
         # served (Reach::Held); -: Unauthenticated. Each pair of cells: the token's item, another.\n\
         # Columns: scope/download named\n",
    );
    let _ = write!(out, "{:<28}", "request");
    for (scope, session) in &columns {
        let _ = write!(out, " {:>12}", heading(scope, session));
    }
    out.push('\n');
    for (mine, theirs) in samples(&own()).iter().zip(samples(&other()).iter()) {
        let _ = write!(out, "{:<28}", name(mine));
        for (_, session) in &columns {
            let cells = format!(
                "{}{}",
                cell(asks(session, mine)),
                cell(asks(session, theirs))
            );
            let _ = write!(out, " {cells:>12}");
        }
        out.push('\n');
    }
    out.push_str(
        "\n# reaches_download(id, media): the token's item or another, its download or another\n",
    );
    for (scope, session) in &columns {
        let _ = write!(out, "{:<28}", heading(scope, session));
        for media in [own(), other()] {
            for id in ["dl-1", "dl-2"] {
                let reaches = reaches_download(session, id, &media);
                let _ = write!(out, " {}", if reaches { 'Y' } else { '-' });
            }
        }
        out.push('\n');
    }
    out
}

#[test]
fn every_request_is_in_the_matrix() {
    assert_every_request_sampled();
}

/// A scope the protocol adds gets its columns on purpose, as a variant of
/// `Request` gets its row: otherwise the table would not change however
/// that scope's sessions were answered.
#[test]
fn every_token_scope_is_in_the_matrix() {
    let sampled: BTreeSet<String> = SCOPES.iter().map(|s| format!("{s:?}")).collect();
    assert_eq!(sampled.len(), SCOPES.len(), "a scope is listed twice");
    let declared = variants(FEDERATION, "TokenScope");
    assert_eq!(
        sampled, declared,
        "SCOPES must list every TokenScope variant, and the table be blessed again \
         with the new columns"
    );
}

#[test]
fn what_a_remote_session_may_ask_is_unchanged() {
    let made = table();
    // Only `1` rewrites the table: any other value, `0` included, compares.
    if std::env::var_os("REMOTE_MATRIX_BLESS").is_some_and(|v| v == "1") {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/it/remote_matrix.txt");
        std::fs::write(path, &made).unwrap();
        return;
    }
    if made != TABLE {
        let (now, was): (Vec<_>, Vec<_>) = (made.lines().collect(), TABLE.lines().collect());
        let mut changed: Vec<_> = now
            .iter()
            .zip(&was)
            .filter(|(made, kept)| made != kept)
            .map(|(made, kept)| format!("  was {kept}\n  now {made}"))
            .collect();
        // Lines past the shorter table's end: a row added or gone.
        changed.extend(
            was.iter()
                .skip(now.len())
                .map(|kept| format!("  gone {kept}")),
        );
        changed.extend(
            now.iter()
                .skip(was.len())
                .map(|made| format!("  new  {made}")),
        );
        panic!(
            "what a remote session may ask changed ({} lines; recorded {}, now {}; \
             REMOTE_MATRIX_BLESS=1 writes the new table, to be reviewed as a change of \
             authorization):\n{}",
            changed.len(),
            was.len(),
            now.len(),
            changed.join("\n")
        );
    }
}

/// RFC-007: a paired server's session, of either token, cannot flush what
/// was kept from Plex, not even of its own item: it is `Unauthenticated`
/// as for no session. (The matrix's `FlushCatalog` row holds it for an
/// item; this names each target.)
#[test]
fn a_paired_server_s_session_cannot_flush() {
    for (_, session) in columns() {
        for target in [
            FlushTarget::Item { id: own() },
            FlushTarget::Library { id: library() },
            FlushTarget::Everything,
        ] {
            assert_eq!(asks(&session, &Request::FlushCatalog { target }), None);
        }
    }
}

/// A download's read is a resource request, not a `Request`, so it has
/// no row: a download token's session reads (the download it reaches,
/// checked where the read is served), whether or not the token names one,
/// and no other session does. As the read checked the scope itself
/// before it asked `allows` (RFC-016 step 21).
#[test]
fn only_a_download_token_s_session_reads_a_download() {
    for (_, session) in columns() {
        let expected = (session.scope == TokenScope::Download).then_some(Reach::Held);
        assert_eq!(
            allows(&session, &RemoteAsk::ReadDownload),
            expected,
            "{session:?}"
        );
    }
}
