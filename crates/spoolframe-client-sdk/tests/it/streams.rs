//! Whether a request waited for the server's stream limit (proposal 4,
//! R0): `sdk.stream_open` says how many times opening its stream was
//! blocked, so a slow image burst in a trace tells the limit from a busy
//! client.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use spoolframe_client_sdk::types::{ClientCapabilities, LibraryId, Platform};
use spoolframe_client_sdk::{Client, ClientOptions, Device, MemoryStorage, Session};
use tracing::field::{Field, Visit};
use tracing_subscriber::layer::{Context, SubscriberExt as _};
use tracing_subscriber::registry::LookupSpan;

use crate::stub::Stub;

/// No test takes this long unless something hangs.
const HANG: Duration = Duration::from_secs(30);

/// Every `streams_blocked` an `sdk.stream_open` span recorded.
#[derive(Clone, Default)]
struct Blocked(Arc<Mutex<Vec<u64>>>);

impl Visit for Blocked {
    fn record_u64(&mut self, field: &Field, value: u64) {
        if field.name() == "streams_blocked" {
            self.0.lock().unwrap().push(value);
        }
    }
    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
}

impl<S: tracing::Subscriber + for<'a> LookupSpan<'a>> tracing_subscriber::Layer<S> for Blocked {
    fn on_record(
        &self,
        id: &tracing::span::Id,
        values: &tracing::span::Record<'_>,
        ctx: Context<'_, S>,
    ) {
        if ctx.span(id).is_some_and(|s| s.name() == "sdk.stream_open") {
            values.record(&mut self.clone());
        }
    }
}

async fn signed_in(stub: &Stub) -> (Client, Session) {
    let device = Device {
        name: "laptop".into(),
        client_name: "sdk-streams-test".into(),
        client_version: "0".into(),
        platform: Platform::Linux,
        capabilities: ClientCapabilities::default(),
    };
    let options = ClientOptions {
        lan_discovery: false,
        ..ClientOptions::default()
    };
    let client = Client::open_with_options(Arc::new(MemoryStorage::default()), device, options)
        .await
        .unwrap();
    client
        .add_address(
            &spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap(),
            stub.addrs(),
        )
        .unwrap();
    client
        .connect(&spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap())
        .await
        .unwrap();
    client
        .pin(
            &spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap(),
            true,
        )
        .await
        .unwrap();
    let alice = client
        .sign_in(
            &spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap(),
            "alice",
            "pw",
            false,
        )
        .await
        .unwrap();
    (client, alice)
}

async fn until(mut done: impl FnMut() -> bool) {
    while !done() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_stream_opened_past_the_server_s_limit_says_it_was_blocked() {
    let stub = Stub::start_limited(1).await;
    stub.stall("items");
    let (_client, alice) = signed_in(&stub).await;
    let blocked = Blocked::default();
    let _traced =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(blocked.clone()));
    let library: LibraryId = "plex:1".parse().unwrap();
    let mut page = Box::pin(alice.items_sorted(&library, 0, 10, None, None));
    let mut values = Box::pin(alice.item_filter_values(&library));
    tokio::time::timeout(HANG, async {
        tokio::select! {
            page = &mut page => panic!("a stalled page was answered: {page:?}"),
            () = until(|| stub.count("items") == 1) => {}
        }
        // The page holds the one stream: the values wait for it.
        tokio::select! {
            page = &mut page => panic!("a stalled page was answered: {page:?}"),
            values = &mut values => panic!("answered past the limit: {values:?}"),
            () = until(|| stub.streams_blocked() > 0) => {}
        }
        stub.release("items");
        let (page, values) = futures_util::future::join(page, values).await;
        assert!(page.is_ok(), "{page:?}");
        assert!(values.is_ok(), "{values:?}");
    })
    .await
    .expect("the test hung");
    let recorded = blocked.0.lock().unwrap().clone();
    assert!(recorded.iter().any(|&n| n > 0), "{recorded:?}");
}
