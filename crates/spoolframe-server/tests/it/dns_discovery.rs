//! Adding a server by a domain (RFC-003): a `_spoolframe.<domain>` TXT
//! record names its key and, optionally, a pkarr server. DNS is a stand-in
//! here ([`FakeDns`]); the server is dialled at its own addresses, given
//! as an app's hints, since nothing publishes it to a pkarr server. The
//! two `#[ignore]` tests read the real records for Fulcrum and connect.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use parking_lot::Mutex;
use spoolframe_client_sdk::{Client, DnsFailure, MemoryStorage, SdkError, TxtError, TxtLookup};

use crate::relays::device_on;
use crate::support::TestServer;

const DOMAIN: &str = "sf.example.org";
/// Asked fully qualified, so no search domain is tried for it.
const NAME: &str = "_spoolframe.sf.example.org.";
const N0: &str = "https://dns.iroh.link/pkarr";

/// DNS as a test says it: each name's TXT records, and how often it was
/// asked.
#[derive(Debug, Default)]
struct FakeDns {
    records: Mutex<HashMap<String, Result<Vec<String>, TxtError>>>,
    asked: AtomicUsize,
}

impl FakeDns {
    fn set(&self, name: &str, answer: Result<Vec<String>, TxtError>) {
        self.records.lock().insert(name.to_owned(), answer);
    }

    fn names(&self, name: &str, endpoint: &str, pkarr: Option<&str>) {
        let mut record = format!("v=1;endpoint={endpoint}");
        if let Some(pkarr) = pkarr {
            record.push_str(&format!(";pkarr={pkarr}"));
        }
        self.set(name, Ok(vec![record]));
    }
}

#[async_trait]
impl TxtLookup for FakeDns {
    async fn txt(&self, name: &str) -> Result<Vec<String>, TxtError> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.records
            .lock()
            .get(name)
            .cloned()
            .unwrap_or(Err(TxtError::NotFound))
    }
}

/// A device whose DNS is `dns`, relays `relays`.
async fn device(relays: bool, storage: Arc<MemoryStorage>, dns: &Arc<FakeDns>) -> Client {
    let client = device_on(relays, storage).await;
    client.use_txt_lookup(dns.clone());
    client
}

/// `server`'s own addresses, as an app's hints: how the device dials it.
fn dialable(client: &Client, server: &TestServer) {
    let addrs = server.server.addr().ip_addrs().copied().collect();
    client
        .add_address(
            &spoolframe_client_sdk::parse_server_key(&server.server.id().to_string()).unwrap(),
            addrs,
        )
        .unwrap();
}

/// The whole flow: the domain read, the key it names connected and
/// pinned with its fingerprint. No pkarr server named and relays off:
/// no lookup is added.
#[tokio::test]
async fn a_server_found_by_its_domain_is_connected_and_pinned() {
    let server = TestServer::start("dns-flow").await;
    let id = crate::support::key(server.server.id());
    let dns = Arc::new(FakeDns::default());
    dns.names(NAME, &id.to_string(), None);
    let client = device(false, Arc::default(), &dns).await;
    dialable(&client, &server);

    let found = client.look_up_domain(" SF.Example.org. ").await.unwrap();
    assert_eq!(found.domain, DOMAIN);
    assert_eq!(found.endpoint_id, id);
    assert_eq!(found.fingerprint, id.fingerprint());
    assert_eq!(found.pkarr, None);
    assert!(client.pkarr_lookups().is_empty());
    // Nothing saved by the lookup.
    assert!(client.servers().await.unwrap().iter().all(|s| !s.pinned));

    client.connect(&id).await.unwrap();
    let pinned = client.pin(&id, true).await.unwrap();
    assert!(pinned.pinned && pinned.verified);
    client.close().await;
    server.stop().await;
}

/// The pkarr server a record names is asked, as an invite's lookup is.
#[tokio::test]
async fn a_records_pkarr_server_joins_the_lookups() {
    let server = TestServer::start("dns-pkarr").await;
    let id = crate::support::key(server.server.id());
    let dns = Arc::new(FakeDns::default());
    dns.names(
        NAME,
        &id.to_string(),
        Some("https://pkarr.example.org/pkarr"),
    );
    let client = device(false, Arc::default(), &dns).await;

    let found = client.look_up_domain(DOMAIN).await.unwrap();
    assert_eq!(
        found.pkarr.as_deref(),
        Some("https://pkarr.example.org/pkarr")
    );
    assert_eq!(client.pkarr_lookups(), ["https://pkarr.example.org/pkarr"]);
    client.close().await;
    server.stop().await;
}

/// No pkarr server named, and the device's relays on: the server is looked up
/// at n0's, as a saved server that names no lookup is.
#[tokio::test]
async fn with_no_pkarr_named_and_relays_on_n0_is_asked() {
    let server = TestServer::start("dns-n0").await;
    let id = crate::support::key(server.server.id());
    let dns = Arc::new(FakeDns::default());
    dns.names(NAME, &id.to_string(), None);
    let client = device(true, Arc::default(), &dns).await;

    client.look_up_domain(DOMAIN).await.unwrap();
    assert_eq!(client.pkarr_lookups(), [N0]);
    client.close().await;
    server.stop().await;
}

/// The domain a saved server was pinned after now names another key:
/// `IdentityChanged`, nothing replaced, until the user approves it with
/// `trust_new_identity`.
#[tokio::test]
async fn another_key_at_the_domain_is_an_identity_change_the_user_approves() {
    let old = TestServer::start("dns-old-key").await;
    let new = TestServer::start("dns-new-key").await;
    let (old_id, new_id) = (old.server.id().to_string(), new.server.id().to_string());
    let dns = Arc::new(FakeDns::default());
    let storage = Arc::new(MemoryStorage::default());
    dns.names(NAME, &old_id, None);
    let client = device(false, storage.clone(), &dns).await;
    dialable(&client, &old);
    client.look_up_domain(DOMAIN).await.unwrap();
    client
        .connect(&spoolframe_client_sdk::parse_server_key(&old_id).unwrap())
        .await
        .unwrap();
    client
        .pin(
            &spoolframe_client_sdk::parse_server_key(&old_id).unwrap(),
            true,
        )
        .await
        .unwrap();
    client.close().await;

    dns.names(NAME, &new_id, None);
    let client = device(false, storage, &dns).await;
    dialable(&client, &new);
    let changed = client.look_up_domain(DOMAIN).await.unwrap_err();
    assert_eq!(
        changed,
        SdkError::IdentityChanged {
            saved: old_id.parse().unwrap(),
            now: new_id.parse().unwrap(),
            server_id: Some(old.server_id.clone()),
        }
    );
    let saved = client.servers().await.unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(
        saved[0].endpoint_id,
        spoolframe_client_sdk::parse_server_key(&old_id).unwrap()
    );

    let trusted = client
        .trust_new_identity(
            &spoolframe_client_sdk::parse_server_key(&old_id).unwrap(),
            &spoolframe_client_sdk::parse_server_key(&new_id).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        trusted.endpoint_id,
        spoolframe_client_sdk::parse_server_key(&new_id).unwrap()
    );
    // The domain is the new key's now.
    assert_eq!(
        client.look_up_domain(DOMAIN).await.unwrap().endpoint_id,
        spoolframe_client_sdk::parse_server_key(&new_id).unwrap()
    );
    client.close().await;
    old.stop().await;
    new.stop().await;
}

/// A wildcard's SPF record beside ours is passed over; alone, it is no
/// Spoolframe record, not a malformed one.
#[tokio::test]
async fn other_txt_records_are_passed_over() {
    let server = TestServer::start("dns-spf").await;
    let id = crate::support::key(server.server.id());
    let dns = Arc::new(FakeDns::default());
    let spf = "v=spf1 include:_spf.example ~all".to_owned();
    dns.set(NAME, Ok(vec![spf.clone(), format!("v=1;endpoint={id}")]));
    let client = device(false, Arc::default(), &dns).await;
    assert_eq!(client.look_up_domain(DOMAIN).await.unwrap().endpoint_id, id);

    dns.set("_spoolframe.other.example.org.", Ok(vec![spf]));
    assert_eq!(
        client
            .look_up_domain("other.example.org")
            .await
            .unwrap_err(),
        SdkError::DomainLookupFailed {
            domain: "other.example.org".into(),
            reason: DnsFailure::NoRecord,
        }
    );
    client.close().await;
    server.stop().await;
}

/// Each refusal says which: several records, one that cannot be used,
/// and DNS with no answer (worth trying again).
#[tokio::test]
async fn a_record_that_cannot_be_used_says_why() {
    let server = TestServer::start("dns-refusals").await;
    let id = crate::support::key(server.server.id());
    let dns = Arc::new(FakeDns::default());
    let client = device(false, Arc::default(), &dns).await;
    let looked_up = |reason| SdkError::DomainLookupFailed {
        domain: DOMAIN.into(),
        reason,
    };

    let record = format!("v=1;endpoint={id}");
    dns.set(NAME, Ok(vec![record.clone(), record]));
    assert_eq!(
        client.look_up_domain(DOMAIN).await.unwrap_err(),
        looked_up(DnsFailure::Several { count: 2 })
    );
    dns.set(NAME, Ok(vec!["v=1;endpoint=abc".into()]));
    let malformed = client.look_up_domain(DOMAIN).await.unwrap_err();
    assert!(
        matches!(
            &malformed,
            SdkError::DomainLookupFailed { reason: DnsFailure::Malformed { reason }, .. }
                if reason.contains("not a server key")
        ),
        "{malformed:?}"
    );
    dns.set(NAME, Err(TxtError::Failed("timed out".into())));
    let no_answer = client.look_up_domain(DOMAIN).await.unwrap_err();
    assert_eq!(no_answer, looked_up(DnsFailure::NoAnswer));
    assert!(no_answer.is_transport());
    client.close().await;
    server.stop().await;
}

/// A name with no record is not asked again for a while; a record found
/// is asked for each lookup, the resolver keeping it for its TTL.
#[tokio::test]
async fn a_name_with_no_record_is_not_asked_again_at_once() {
    let server = TestServer::start("dns-cache").await;
    let id = crate::support::key(server.server.id());
    let dns = Arc::new(FakeDns::default());
    let client = device(false, Arc::default(), &dns).await;

    for _ in 0..3 {
        assert!(client.look_up_domain("missing.example.org").await.is_err());
    }
    assert_eq!(dns.asked.load(Ordering::SeqCst), 1);

    dns.names(NAME, &id.to_string(), None);
    client.look_up_domain(DOMAIN).await.unwrap();
    client.look_up_domain(DOMAIN).await.unwrap();
    assert_eq!(dns.asked.load(Ordering::SeqCst), 3);
    client.close().await;
    server.stop().await;
}

/// Fulcrum's key, as `_spoolframe.sf.coldsteel.casa` and
/// `_spoolframe.sf-pkarr.coldsteel.casa` name it.
const FULCRUM: &str = "9e80325910d054d2b7f4f2e50bb5fa0fd197b71c58e7441a660ada1c3ee522d3";

/// Read a real record with the system's resolver, and connect to the key
/// it names: only `Hello`, no sign-in. A resolver that answers
/// `sf.coldsteel.casa` itself (the home LAN's) has no `_spoolframe`
/// record under it: run these from outside it, or with public DNS.
async fn live(domain: &str, pkarr: Option<&str>) {
    let client = device_on(true, Arc::default()).await;
    let found = client.look_up_domain(domain).await.unwrap();
    assert_eq!(
        found.endpoint_id,
        spoolframe_client_sdk::parse_server_key(FULCRUM).unwrap()
    );
    assert_eq!(found.pkarr.as_deref(), pkarr);
    let entry = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        client.connect(&found.endpoint_id),
    )
    .await
    .expect("connected in a minute")
    .unwrap();
    assert_eq!(
        entry.endpoint_id,
        spoolframe_client_sdk::parse_server_key(FULCRUM).unwrap()
    );
    client.close().await;
}

/// The live record with no pkarr server: found at n0's.
#[tokio::test]
#[ignore = "reads public DNS and dials Fulcrum"]
async fn live_sf_coldsteel_casa_resolves_and_connects() {
    live("sf.coldsteel.casa", None).await;
}

/// The live record naming n0's pkarr server.
#[tokio::test]
#[ignore = "reads public DNS and dials Fulcrum"]
async fn live_sf_pkarr_coldsteel_casa_resolves_and_connects() {
    live("sf-pkarr.coldsteel.casa", Some(N0)).await;
}
