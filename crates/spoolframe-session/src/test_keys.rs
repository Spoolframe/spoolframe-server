//! Device keys for tests.

/// A device's key named `name` in a test: the same for the same name,
/// another for another.
pub(crate) fn test_key(name: &str) -> spoolframe_protocol::EndpointKey {
    spoolframe_protocol::EndpointKey::from_bytes(*blake3::hash(name.as_bytes()).as_bytes())
}
