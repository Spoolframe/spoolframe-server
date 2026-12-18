//! Items the SDK's tests build, the same in each.

use sha2::Digest;
use spoolframe_protocol::SearchHit;
use spoolframe_types::{Item, LibraryServer};

/// The device the SDK's tests run as.
pub fn device() -> crate::Device {
    crate::Device {
        name: "test".into(),
        client_name: "spoolframe-sdk-test".into(),
        client_version: "0".into(),
        platform: crate::types::Platform::Cli,
        capabilities: Default::default(),
    }
}

/// A film of 2016, 100 minutes long, not played.
pub fn movie(id: &str, title: &str) -> Item {
    serde_json::from_value(serde_json::json!({
        "kind": "movie", "id": id, "title": title, "year": 2016,
        "release_date": null, "summary": null, "content_rating": null,
        "duration": 6_000_000, "artwork": [],
        "playback": { "position": null, "watched": false },
    }))
    .expect("a movie")
}

/// `item` found by a federated search, on the paired server `origin`
/// (online) or on the user's own.
pub fn hit(item: Item, origin: Option<&str>) -> SearchHit {
    SearchHit {
        play_from: item.id().clone(),
        origin: origin.map(|o| LibraryServer {
            server_id: o.parse().expect("a server id"),
            name: o.to_uppercase(),
            online: true,
        }),
        also_on: Vec::new(),
        item,
    }
}

/// A server's key named `name` in a test: the same for the same name,
/// another for another.
pub fn key_of(name: &str) -> spoolframe_protocol::EndpointKey {
    let digest = sha2::Sha256::digest(name.as_bytes());
    crate::client::endpoint_key(&iroh::SecretKey::from_bytes(&digest.into()).public())
}
