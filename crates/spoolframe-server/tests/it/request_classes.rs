//! How client/1 classes every `Request` the protocol has: one row per
//! variant, a column per classifier (`client::class_row`). The table is
//! `request_classes.txt`, next to this file, recorded from the
//! classifiers as they were before any of them was rewritten into one
//! exhaustive class. A rewrite that changes a class changes the table,
//! and is seen in review.
//!
//! `REQUEST_CLASSES_BLESS=1` writes the table this build makes.

use std::fmt::Write as _;

use spoolframe_server::client::class_row;

use crate::request_samples::{assert_every_request_sampled, name, own, samples};

const TABLE: &str = include_str!("request_classes.txt");

/// The table: a heading, then a line per variant. The heading's legend
/// is as first blessed; the last column, `service`, added since, is the
/// code that answers the request (`classify::Service`).
fn table() -> String {
    let mut out = String::from(
        "# How client/1 classes each request (tests/it/request_classes.rs).\n\
         # cat: the catalog service enters the hidden scope; vod: the playback service does;\n\
         # abn: abandoned when unwaited; rty: retry-safe; pool; reserve: bytes; str: strangers'\n\
         # budget; kpt: kept briefly; pb: names a playback; sub: hears subtitle timings;\n\
         # dl: needs downloads (a local user); add: a download add-on's item; fed: a paired\n\
         # server's rows; pre: before sign-in; feature: the feature it needs.\n",
    );
    let _ = writeln!(
        out,
        "{:<28} c v a r {:<9} {:>8} s k p s d a f p feature service",
        "request", "pool", "reserve"
    );
    for request in samples(&own()) {
        let _ = writeln!(out, "{:<28} {}", name(&request), class_row(&request));
    }
    out
}

#[test]
fn every_request_has_a_class_row() {
    assert_every_request_sampled();
}

#[test]
fn the_requests_classes_are_unchanged() {
    let made = table();
    // Only `1` rewrites the table: any other value, `0` included, compares.
    if std::env::var_os("REQUEST_CLASSES_BLESS").is_some_and(|v| v == "1") {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/it/request_classes.txt");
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
            "how a request is classed changed ({} lines; recorded {}, now {}; \
             REQUEST_CLASSES_BLESS=1 writes the new table, to be reviewed):\n{}",
            changed.len(),
            was.len(),
            now.len(),
            changed.join("\n")
        );
    }
}

/// What came of asking one request.
enum Asked {
    /// An answer, whatever it says.
    Answered(Box<spoolframe_protocol::Response>),
    /// None within its wait: an answer under way. The dispatch's fallback
    /// answers at once, so this is not it, but only the requests in
    /// [`MAY_WAIT`] are let wait.
    Waiting,
    /// The stream or the connection broke, or the reply did not decode.
    Broke(String),
}

impl std::fmt::Display for Asked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Asked::Answered(response) => write!(f, "answered {response:?}"),
            Asked::Waiting => f.write_str("no answer yet"),
            Asked::Broke(why) => write!(f, "broke: {why}"),
        }
    }
}

/// The answer to `request` in `session` on `client`, sent as it is, with
/// no revision looked up nor resource stream opened for it.
async fn answer(
    client: &crate::support::TestClient,
    session: &spoolframe_protocol::SessionId,
    request: spoolframe_protocol::Request,
) -> Asked {
    use spoolframe_protocol::codec::{read_reply, write_frame};
    use spoolframe_protocol::rpc::{RpcRequest, RpcResponse};
    use spoolframe_protocol::streams::bi;
    use tokio::io::AsyncWriteExt;
    const WAIT: std::time::Duration = std::time::Duration::from_secs(2);
    fn broke(what: &str, e: impl std::fmt::Debug) -> String {
        format!("{what}: {e:?}")
    }
    let asked = async {
        let (mut send, mut recv) = client.conn.open_bi().await.map_err(|e| broke("open", e))?;
        send.write_u8(bi::RPC)
            .await
            .map_err(|e| broke("write", e))?;
        let wire = RpcRequest {
            envelope: spoolframe_protocol::RequestEnvelope {
                session: Some(session.clone()),
                request,
            },
            operation: Some(client.operation()),
            expected_revision: None,
            trace: None,
        };
        write_frame(&mut send, &wire)
            .await
            .map_err(|e| broke("write", e))?;
        send.finish().map_err(|e| broke("finish", e))?;
        let reply: RpcResponse = read_reply(&mut recv).await.map_err(|e| broke("read", e))?;
        Ok::<_, String>(reply.reply.response)
    };
    match tokio::time::timeout(WAIT, asked).await {
        Ok(Ok(response)) => Asked::Answered(Box::new(response)),
        Ok(Err(why)) => Asked::Broke(why),
        Err(_) => Asked::Waiting,
    }
}

/// The requests whose answer may still be under way after the wait:
/// each would wait on something this test never gives it. None does.
const MAY_WAIT: &[&str] = &[];

/// Whether `asked`, of the request `named`, is an answer from one of the
/// dispatch's arms: not its fallback, not a broken stream or an undecoded
/// reply, and not still under way unless the request may wait.
fn answered(named: &str, asked: &Asked) -> bool {
    match asked {
        Asked::Answered(response) => !left_unanswered(response),
        Asked::Waiting => MAY_WAIT.contains(&named),
        Asked::Broke(_) => false,
    }
}

/// Whether `response` is the dispatch's fallback: a request classed as
/// answered after sign-in that no arm answers.
fn left_unanswered(response: &spoolframe_protocol::Response) -> bool {
    matches!(
        response,
        spoolframe_protocol::Response::Err(spoolframe_protocol::Error::Unsupported { request })
            if request == "not answered after sign-in"
    )
}

/// Every request made after sign-in reaches an arm of client/1's
/// dispatch: none is answered by its fallback. An admin on a device that
/// named every feature and the experimental `federation` asks each, as it
/// is: what it is refused (an id that names nothing, a wrong password) is
/// an answer. The requests that end the session are each asked last, in
/// one of their own. The proof for moving the dispatch's arms: one left
/// behind is answered by the fallback.
#[tokio::test]
async fn no_signed_in_request_is_left_unanswered() {
    use crate::support::{ServerOptions, TestServer, fresh_dir};
    use spoolframe_protocol::Request;
    let server = TestServer::start_with(
        fresh_dir("request-classes-answered").await,
        ServerOptions {
            federation: true,
            smart_crop: true,
            ..ServerOptions::default()
        },
    )
    .await;
    server.add_user("root", "correct horse", None).await;
    server
        .store
        .set_role("root", spoolframe_types::Role::Admin)
        .await
        .unwrap();
    let signed_in = || async {
        let client = server.client().await;
        // On a platform with downloads, so their gates let them by.
        let hello = spoolframe_protocol::Hello {
            protocol_version: spoolframe_protocol::PROTOCOL_VERSION,
            client_name: "test".into(),
            client_version: "0".into(),
            platform: spoolframe_types::Platform::Ios,
            device_name: None,
            capabilities: Some(Default::default()),
            experimental: vec![spoolframe_protocol::experimental::FEDERATION.into()],
            features: spoolframe_protocol::Features::all(),
            language: None,
        };
        assert!(matches!(
            client.call(None, Request::Hello(hello)).await,
            spoolframe_protocol::Response::Ok(spoolframe_protocol::Reply::ServerInfo(_))
        ));
        let session = client.login("root", "correct horse").await;
        (client, session)
    };
    let ends_session = |request: &Request| {
        matches!(
            request,
            Request::Logout
                | Request::LeaveServer
                | Request::Untie { .. }
                | Request::ForgetDevice { .. }
        )
    };
    let (requests, last): (Vec<_>, Vec<_>) = samples(&own())
        .into_iter()
        .filter(|request| !request.is_pre_auth())
        .partition(|request| !ends_session(request));
    let mut unanswered = Vec::new();
    let (client, session) = signed_in().await;
    for request in requests {
        let named = name(&request);
        let asked = answer(&client, &session, request).await;
        if !answered(&named, &asked) {
            unanswered.push(format!("{named}: {asked}"));
        }
    }
    for request in last {
        let named = name(&request);
        let (client, session) = signed_in().await;
        let asked = answer(&client, &session, request).await;
        if !answered(&named, &asked) {
            unanswered.push(format!("{named}: {asked}"));
        }
    }
    assert!(
        unanswered.is_empty(),
        "not answered by an arm of the dispatch: {unanswered:#?}"
    );
    server.stop().await;
}

/// The extractors that read a request's fields (`playback_of`,
/// `subtitle_heard`, `addon_item`) keep a wildcard, as `Request` is
/// `#[non_exhaustive]`: each names the requests its class says it does,
/// two lists held to each other.
#[test]
fn the_extractors_agree_with_the_classes() {
    let wrong: Vec<String> = samples(&own())
        .iter()
        .filter_map(|request| {
            spoolframe_server::client::extractors_disagree(request)
                .map(|why| format!("{}: {why}", name(request)))
        })
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}
