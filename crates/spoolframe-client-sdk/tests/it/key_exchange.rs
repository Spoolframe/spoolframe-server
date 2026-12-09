//! Post-quantum key exchange (0.21). Every endpoint, the app's and the
//! server's, takes rustls's aws-lc-rs provider (iroh's `presets::Minimal`);
//! with rustls's `prefer-post-quantum` the provider lists the hybrid
//! X25519MLKEM768 first, so two current peers agree on it and a recorded
//! session cannot be opened later by breaking X25519 alone. A peer built
//! before it still connects, on X25519.

use std::sync::Arc;

use rustls::crypto::{CryptoProvider, aws_lc_rs};
use rustls::pki_types::{PrivateKeyDer, ServerName};
use rustls::{
    ClientConfig, ClientConnection, NamedGroup, RootCertStore, ServerConfig, ServerConnection,
};

/// The provider an endpoint is built with: what `presets::Minimal` takes.
fn current() -> CryptoProvider {
    aws_lc_rs::default_provider()
}

/// A peer from before 0.21: aws-lc-rs without `prefer-post-quantum`,
/// X25519 first and the hybrid last.
fn before_0_21() -> CryptoProvider {
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = vec![
        aws_lc_rs::kx_group::X25519,
        aws_lc_rs::kx_group::SECP256R1,
        aws_lc_rs::kx_group::SECP384R1,
        aws_lc_rs::kx_group::X25519MLKEM768,
    ];
    provider
}

/// Runs one TLS 1.3 handshake in memory and returns the group both sides
/// agreed on.
fn agreed_group(client: CryptoProvider, server: CryptoProvider) -> NamedGroup {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let key = PrivateKeyDer::Pkcs8(certified.signing_key.serialize_der().into());
    let server_config = ServerConfig::builder_with_provider(Arc::new(server))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certified.cert.der().clone()], key)
        .unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(certified.cert.der().clone()).unwrap();
    let client_config = ClientConfig::builder_with_provider(Arc::new(client))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let mut client = ClientConnection::new(
        Arc::new(client_config),
        ServerName::try_from("localhost").unwrap(),
    )
    .unwrap();
    let mut server = ServerConnection::new(Arc::new(server_config)).unwrap();

    while client.is_handshaking() || server.is_handshaking() {
        let mut wire = Vec::new();
        while client.wants_write() {
            client.write_tls(&mut wire).unwrap();
        }
        let mut read = &wire[..];
        while !read.is_empty() {
            server.read_tls(&mut read).unwrap();
        }
        server.process_new_packets().unwrap();

        let mut wire = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut wire).unwrap();
        }
        let mut read = &wire[..];
        while !read.is_empty() {
            client.read_tls(&mut read).unwrap();
        }
        client.process_new_packets().unwrap();
    }
    let group = client
        .negotiated_key_exchange_group()
        .expect("a finished handshake has a group")
        .name();
    assert_eq!(
        Some(group),
        server.negotiated_key_exchange_group().map(|g| g.name()),
        "both sides name the same group"
    );
    group
}

#[test]
fn two_current_peers_agree_on_the_hybrid_post_quantum_group() {
    assert_eq!(
        agreed_group(current(), current()),
        NamedGroup::X25519MLKEM768
    );
}

#[test]
fn an_app_from_before_0_21_still_connects_to_a_current_server() {
    agreed_group(before_0_21(), current());
}

#[test]
fn a_current_app_still_connects_to_a_server_from_before_0_21() {
    agreed_group(current(), before_0_21());
}
