//! Adding a server by a domain name its operator published a DNS record
//! at (RFC-003): `_spoolframe.<domain>` names the key to dial and,
//! optionally, the pkarr server its signed record is looked up at
//! ([`spoolframe_protocol::dns_record`]).
//!
//! The app's flow is [`Client::look_up_server`]'s, with DNS in place of a
//! web document:
//!
//! 1. [`Client::look_up_domain`] with the domain: the key, its
//!    fingerprint and the pkarr URL, for "Add this server?". The URL joins
//!    the endpoint's lookups as an invite's does ([`Client::look_up_at`]);
//!    nothing is saved and nothing is dialled.
//! 2. [`Client::connect`] with the key: the QUIC handshake proves the
//!    server answering holds it. That, not DNS, is what is trusted.
//! 3. [`Client::pin`]: it keeps the domain, so a later lookup there that
//!    names another key is [`SdkError::IdentityChanged`], which only
//!    [`Client::trust_new_identity`] accepts.
//!
//! The record is read with the endpoint's own DNS resolver, which keeps
//! an answer for its TTL. A name with no Spoolframe record is not asked
//! again for [`MISS_FOR`] (at most [`MAX_MISSES`] names).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use iroh::EndpointId;
use spoolframe_protocol::dns_record::{self, PREFIX, SelectError};
use spoolframe_protocol::fingerprint;
use spoolframe_protocol::invite::Invite;

use crate::client::{Client, parse_id};
use crate::servers;
use crate::{DnsFailure, SdkError, is_invite_link};

/// How long a lookup's DNS query may take.
const DNS_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a name with no Spoolframe record is not asked again.
pub(crate) const MISS_FOR: Duration = Duration::from_secs(60);
/// The most such names kept.
const MAX_MISSES: usize = 256;

/// What a domain's record names ([`Client::look_up_domain`]): the
/// connection descriptor, and what the app shows of it. Nothing is
/// saved.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct DomainLookup {
    /// The domain, as it was looked up: lowercase, no trailing dot.
    pub domain: String,
    /// The server's key, hex: what [`Client::connect`] and
    /// [`Client::pin`] take.
    pub endpoint_id: String,
    /// The key's fingerprint, for the user to compare with the one the
    /// server's web UI shows.
    pub fingerprint: String,
    /// The pkarr server the record names, where the server's record is
    /// looked up.
    pub pkarr: Option<String>,
}

/// A TXT lookup: each record at `name`, its character strings joined.
/// The endpoint's resolver; a test's stands in for DNS.
#[async_trait]
pub trait TxtLookup: std::fmt::Debug + Send + Sync + 'static {
    async fn txt(&self, name: &str) -> Result<Vec<String>, TxtError>;
}

/// Why a TXT lookup has no records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxtError {
    /// The name does not exist, or has no TXT records.
    NotFound,
    /// No answer now: no DNS server, a timeout.
    Failed(String),
}

/// The endpoint's resolver: n0-dns-resolver, which keeps answers for
/// their TTL.
#[derive(Debug)]
pub(crate) struct ResolverTxt(pub(crate) iroh::Endpoint);

#[async_trait]
impl TxtLookup for ResolverTxt {
    async fn txt(&self, name: &str) -> Result<Vec<String>, TxtError> {
        use iroh::dns::DnsError;
        let resolver = self
            .0
            .dns_resolver()
            .map_err(|e| TxtError::Failed(e.to_string()))?;
        match resolver.lookup_txt(name, DNS_TIMEOUT).await {
            Ok(records) => {
                let records: Vec<String> = records
                    .map(|r| dns_record::joined(&r.iter().collect::<Vec<_>>()))
                    .collect();
                if records.is_empty() {
                    Err(TxtError::NotFound)
                } else {
                    Ok(records)
                }
            }
            Err(DnsError::NxDomain { .. }) => Err(TxtError::NotFound),
            Err(e) => Err(TxtError::Failed(e.to_string())),
        }
    }
}

/// Names with no Spoolframe record lately, and when.
#[derive(Debug, Default)]
pub(crate) struct Misses(HashMap<String, Instant>);

impl Misses {
    fn recent(&self, domain: &str) -> bool {
        self.0.get(domain).is_some_and(|at| at.elapsed() < MISS_FOR)
    }

    fn mark(&mut self, domain: &str) {
        if self.0.len() >= MAX_MISSES {
            self.0.retain(|_, at| at.elapsed() < MISS_FOR);
            if self.0.len() >= MAX_MISSES {
                self.0.clear();
            }
        }
        self.0.insert(domain.to_owned(), Instant::now());
    }

    fn forget(&mut self, domain: &str) {
        self.0.remove(domain);
    }
}

/// What a person typed as a domain, as DNS asks for it: trimmed,
/// lowercase, no trailing dot; an internationalized name in its ASCII
/// form. An address with a scheme or a path, an IP address, an invite
/// link or a key is refused with what to type instead.
pub(crate) fn domain_name(typed: &str) -> Result<String, SdkError> {
    let typed = typed.trim().trim_end_matches('.');
    let refuse = |why: &str| SdkError::InvalidInput(format!("{typed:?} {why}"));
    if typed.is_empty() {
        return Err(SdkError::InvalidInput("type the server's domain".into()));
    }
    if is_invite_link(typed) {
        return Err(refuse("is an invite link: open it as an invite"));
    }
    if parse_id(typed).is_ok() {
        return Err(refuse("is a server key: connect to it directly"));
    }
    if typed.contains("://") || typed.contains('/') || typed.contains('@') {
        return Err(refuse(
            "is not a domain: type only the name, such as sf.example.org",
        ));
    }
    let host = url::Host::parse(typed).map_err(|_| refuse("is not a domain name"))?;
    match host {
        url::Host::Domain(name) if name.contains('.') => Ok(name.to_ascii_lowercase()),
        url::Host::Domain(_) => Err(refuse("is not a full domain name, such as sf.example.org")),
        _ => Err(refuse(
            "is an IP address: DNS discovery needs a domain name",
        )),
    }
}

impl Client {
    /// Add a server by a domain whose operator published a
    /// `_spoolframe.<domain>` TXT record (RFC-003): read the record and
    /// say the key, its fingerprint and the pkarr server it names, for
    /// "Add this server?". Nothing is saved, and the server is not
    /// dialled.
    ///
    /// The pkarr URL joins the lookups servers are found at, as an
    /// invite's does; with none, and relays on, the server is looked up
    /// at n0's pkarr server,
    /// as a saved server that names no lookup is. Go on with
    /// [`Client::connect`] (the handshake proves the key) and
    /// [`Client::pin`], which keeps the domain.
    ///
    /// Refusals:
    /// - [`SdkError::InvalidInput`]: not a domain (an address with a
    ///   scheme or path, an IP address, an invite link or a key, each
    ///   with what to do instead); nothing is asked.
    /// - [`SdkError::DomainLookupFailed`] with its [`DnsFailure`]: no
    ///   Spoolframe record there (`NoRecord`; only other TXT records, as
    ///   a wildcard's SPF, count as none), more than one (`Several`), one
    ///   that cannot be used (`Malformed`, saying what to change), or no
    ///   answer from DNS (`NoAnswer`, worth trying again).
    /// - [`SdkError::IdentityChanged`]: a saved server was pinned after a
    ///   lookup of this domain and the record now names another key.
    ///   [`Client::trust_new_identity`]`(saved, now)` approves it if the
    ///   user says so; nothing approves it otherwise.
    pub async fn look_up_domain(&self, domain: &str) -> Result<DomainLookup, SdkError> {
        let domain = domain_name(domain)?;
        let failed = |reason| SdkError::DomainLookupFailed {
            domain: domain.clone(),
            reason,
        };
        if self.inner.dns_misses.lock().recent(&domain) {
            return Err(failed(DnsFailure::NoRecord));
        }
        let lookup = self.txt_lookup();
        // Fully qualified: a relative name is tried under the network's
        // search domains too, whose answer would be taken as this one's.
        let name = format!("{PREFIX}{domain}.");
        let records = match lookup.txt(&name).await {
            Ok(records) => records,
            Err(TxtError::NotFound) => Vec::new(),
            Err(TxtError::Failed(e)) => {
                tracing::debug!(name, error = e, "no DNS answer for a server's domain");
                return Err(failed(DnsFailure::NoAnswer));
            }
        };
        let descriptor = match dns_record::select(&records) {
            Ok(descriptor) => descriptor,
            Err(SelectError::NoRecord) => {
                self.inner.dns_misses.lock().mark(&domain);
                return Err(failed(DnsFailure::NoRecord));
            }
            Err(SelectError::Several(count)) => {
                return Err(failed(DnsFailure::Several {
                    count: u32::try_from(count).unwrap_or(u32::MAX),
                }));
            }
            Err(SelectError::Bad(e)) => {
                return Err(failed(DnsFailure::Malformed {
                    reason: e.to_string(),
                }));
            }
        };
        self.inner.dns_misses.lock().forget(&domain);
        let id: EndpointId = parse_id(&descriptor.endpoint).map_err(|_| {
            failed(DnsFailure::Malformed {
                reason: format!(
                    "the record's endpoint {:?} is not a server key",
                    descriptor.endpoint
                ),
            })
        })?;
        let invite = Invite {
            server: id.to_string(),
            lookup: descriptor.pkarr.clone(),
            ..Invite::default()
        };
        // As an invite's lookup: its pkarr server is asked from now on.
        self.take_hints(&invite, id);
        if descriptor.pkarr.is_none() && self.inner.relay_policy.default() {
            self.look_up_at(servers::N0_LOOKUP);
        }
        let origin = format!("dns:{domain}");
        self.inner
            .looked_up
            .lock()
            .insert(id, (origin.clone(), invite));
        let saved = servers::load(self.inner.storage.as_ref()).await?;
        if let Some(old) = crate::server_lookup::key_changed(&saved, &origin, id) {
            tracing::warn!(
                domain,
                saved = old.endpoint_id,
                now = %id,
                "the domain a saved server was looked up at names another key"
            );
            return Err(SdkError::IdentityChanged {
                saved: old.endpoint_id.clone(),
                now: id.to_string(),
                server_id: old.server_id.clone(),
            });
        }
        Ok(DomainLookup {
            domain,
            endpoint_id: id.to_string(),
            fingerprint: fingerprint::fingerprint(id.as_bytes()),
            pkarr: descriptor.pkarr,
        })
    }

    fn txt_lookup(&self) -> std::sync::Arc<dyn TxtLookup> {
        match &*self.inner.txt_lookup.lock() {
            Some(lookup) => lookup.clone(),
            None => std::sync::Arc::new(ResolverTxt(self.inner.endpoint.clone())),
        }
    }

    /// Read `_spoolframe` records with `lookup` in place of DNS: a test's.
    /// Never in an app.
    #[cfg(any(test, feature = "test-http-lookup"))]
    #[doc(hidden)]
    pub fn use_txt_lookup(&self, lookup: std::sync::Arc<dyn TxtLookup>) {
        *self.inner.txt_lookup.lock() = Some(lookup);
    }

    /// The pkarr servers servers are looked up at now, sorted: a test's.
    #[cfg(any(test, feature = "test-http-lookup"))]
    #[doc(hidden)]
    pub fn pkarr_lookups(&self) -> Vec<String> {
        let mut lookups: Vec<String> = self.inner.lookups.lock().iter().cloned().collect();
        lookups.sort();
        lookups
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_domain_is_trimmed_and_lowercased() {
        assert_eq!(
            domain_name(" SF.Example.org. \n").unwrap(),
            "sf.example.org"
        );
    }

    #[test]
    fn an_internationalized_domain_is_asked_in_ascii() {
        assert_eq!(
            domain_name("bücher.example").unwrap(),
            "xn--bcher-kva.example"
        );
    }

    #[test]
    fn what_is_no_domain_is_refused_with_what_to_type() {
        for typed in [
            "",
            "https://sf.example.org",
            "sf.example.org/path",
            "192.0.2.7",
            "[2001:db8::1]",
            "localhost",
            "user@sf.example.org",
            "9e80325910d054d2b7f4f2e50bb5fa0fd197b71c58e7441a660ada1c3ee522d3",
        ] {
            assert!(
                matches!(domain_name(typed), Err(SdkError::InvalidInput(_))),
                "{typed:?}"
            );
        }
    }

    #[test]
    fn a_miss_is_kept_for_a_while_and_bounded() {
        let mut misses = Misses::default();
        misses.mark("a.example");
        assert!(misses.recent("a.example"));
        assert!(!misses.recent("b.example"));
        for n in 0..MAX_MISSES + 10 {
            misses.mark(&format!("{n}.example"));
        }
        assert!(misses.0.len() <= MAX_MISSES);
        misses.forget("a.example");
        assert!(!misses.recent("a.example"));
    }
}
