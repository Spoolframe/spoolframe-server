//! Finding a server by a domain name (RFC-003): a TXT record at
//! `_spoolframe.<domain>` says which key to dial and, optionally, which
//! pkarr server to ask for the server's signed record.
//!
//! ```text
//! _spoolframe.sf.example.org. IN TXT "v=1;endpoint=<64 hex digits>;pkarr=https://dns.iroh.link/pkarr"
//! ```
//!
//! The record is v1: `key=value` fields split by `;`, each key at most
//! once; `v` and `endpoint` are required, `pkarr` is optional, and any
//! other key is passed over, so a later version may add fields. A
//! record's character strings are joined before it is read (a long one is
//! split in 255-byte strings); separate records never are.
//!
//! A name may have other TXT records beside it (a zone's wildcard can
//! answer for `_spoolframe.<anything>` with its apex's SPF record): only
//! one whose first field is `v=<digits>` is a Spoolframe record
//! ([`is_spoolframe`]). Exactly one of those must be there
//! ([`select`]).
//!
//! DNS only names the key. The connection proves the server holds it,
//! and the device pins it on first use as it pins any server.

use std::fmt;

use crate::EndpointKey;
use crate::invite::is_relay_url;

/// What the record's name starts with: `_spoolframe.<domain>`.
pub const PREFIX: &str = "_spoolframe.";

/// The record version this build reads and writes.
pub const VERSION: &str = "1";

/// The longest character string a TXT record holds, in bytes.
pub const MAX_STRING: usize = 255;

/// What a Spoolframe TXT record says: the server's key, hex, and the
/// pkarr server its signed record is looked up at, if it names one. What an
/// app connects with, and what a later signed advertisement (RFC-005)
/// carries too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionDescriptor {
    /// The server's `EndpointId`.
    pub endpoint: EndpointKey,
    /// A pkarr server's `http(s)` URL: a lookup service, never a
    /// transport relay, which only the signed record names.
    pub pkarr: Option<String>,
}

/// Why a Spoolframe record cannot be used. Each says what to change in
/// the record.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RecordError {
    #[error("the record has no version: it must start with \"v=1;\"")]
    NoVersion,
    #[error(
        "the record is version {0}; this app reads version 1: update the app, or publish a v=1 record"
    )]
    UnsupportedVersion(String),
    #[error(
        "the record has no endpoint: add \"endpoint=<the server key>\" (the Server page shows it)"
    )]
    NoEndpoint,
    #[error(
        "the record's endpoint {0:?} is not a server key: it is 64 hex digits, as the Server page shows it"
    )]
    BadEndpoint(String),
    #[error("the record has {0:?} twice: keep one")]
    DuplicateKey(String),
    #[error("the record's field {0:?} is not key=value: fields are split by \";\"")]
    NotKeyValue(String),
    #[error("the record's pkarr {0:?} is not an http(s) URL of a pkarr server")]
    BadPkarr(String),
}

/// Why what an operator typed is not a domain a record can be published
/// at ([`domain`]). Each says what to type instead.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DomainError {
    #[error("type the domain apps will use, such as sf.example.com")]
    Empty,
    #[error(
        "{0:?} is not a domain: type only the name, such as sf.example.com, with no scheme, path or port"
    )]
    NotAName(String),
    #[error("{0:?} is an IP address: the record goes at a domain name, such as sf.example.com")]
    Address(String),
    #[error("{0:?} is not a full domain name: it needs a dot, such as sf.example.com")]
    OneLabel(String),
}

/// The domain an operator typed, as the record's name is made from it:
/// trimmed, one trailing dot dropped, lowercase, an internationalized
/// name in its ASCII form. A scheme, path, port, user, IP address, a
/// single label or a label DNS cannot hold is refused.
pub fn domain(typed: &str) -> Result<String, DomainError> {
    let trimmed = typed.trim();
    let name = trimmed.strip_suffix('.').unwrap_or(trimmed);
    if name.is_empty() {
        return Err(DomainError::Empty);
    }
    let not_a_name = || DomainError::NotAName(trimmed.to_owned());
    // `:` is a port, or an IPv6 address: neither is a name.
    if name.contains(['/', ':', '@', '?', '#', '\\', '[', ']'])
        || name.contains(char::is_whitespace)
    {
        return Err(not_a_name());
    }
    let host = url::Host::parse(name).map_err(|_| not_a_name())?;
    let url::Host::Domain(ascii) = host else {
        return Err(DomainError::Address(trimmed.to_owned()));
    };
    let ascii = ascii.to_ascii_lowercase();
    let label_ok = |label: &str| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    if ascii.len() > 253 || !ascii.split('.').all(label_ok) {
        return Err(not_a_name());
    }
    if !ascii.contains('.') {
        return Err(DomainError::OneLabel(trimmed.to_owned()));
    }
    Ok(ascii)
}

/// The name the record goes at for `domain` ([`domain`]'s):
/// `_spoolframe.<domain>`.
pub fn record_name(domain: &str) -> String {
    format!("{PREFIX}{domain}")
}

/// The TTL to publish the record with while trying it, in seconds: a
/// change is seen within five minutes.
pub const TESTING_TTL: u32 = 300;

/// Why no record can be used at a name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SelectError {
    /// No TXT record at the name is a Spoolframe record: none at all, or
    /// only others (an SPF record a wildcard answers with).
    #[error(
        "no Spoolframe record: add a TXT record at {PREFIX}<domain>, as the Server page shows it"
    )]
    NoRecord,
    /// More than one is, and they cannot be told apart.
    #[error("{0} Spoolframe records: keep exactly one TXT record starting with \"v=\" at the name")]
    Several(usize),
    /// The one there cannot be used.
    #[error(transparent)]
    Bad(#[from] RecordError),
}

/// A TXT record as DNS gives it: its character strings, joined.
pub fn joined<S: AsRef<[u8]>>(strings: impl IntoIterator<Item = S>) -> String {
    let mut bytes = Vec::new();
    for s in strings {
        bytes.extend_from_slice(s.as_ref());
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// `text` as a zone file's character strings would hold it: a record a
/// DNS provider kept with the quotes pasted in (`"v=1;…"`, or several
/// strings `"…" "…"`) is read as its strings joined. Any other text is
/// read as it is.
fn unquoted(text: &str) -> std::borrow::Cow<'_, str> {
    let text = text.trim();
    let Some(inner) = text.strip_prefix('"').and_then(|t| t.strip_suffix('"')) else {
        return text.into();
    };
    // Between the strings, only spaces: `a" "b` splits as a, " ", b.
    let parts: Vec<&str> = inner.split('"').collect();
    let between_is_blank = parts.iter().skip(1).step_by(2).all(|p| p.trim().is_empty());
    if parts.len() % 2 == 1 && between_is_blank {
        parts.iter().step_by(2).copied().collect::<String>().into()
    } else {
        text.into()
    }
}

/// A record's fields, trimmed, with no empty one (a trailing `;` is
/// nothing).
fn fields(text: &str) -> impl Iterator<Item = &str> {
    text.split(';').map(str::trim).filter(|f| !f.is_empty())
}

/// A field's key and value, each trimmed: `v = 1` is `("v", "1")`.
fn key_value(field: &str) -> Option<(&str, &str)> {
    field.split_once('=').map(|(k, v)| (k.trim(), v.trim()))
}

/// Whether `text`, a TXT record's joined strings, is a Spoolframe
/// record: its first field is `v=<digits>`, read as [`parse`] reads
/// fields. `v=spf1 …` is not.
pub fn is_spoolframe(text: &str) -> bool {
    let text = unquoted(text);
    fields(&text)
        .next()
        .and_then(key_value)
        .is_some_and(|(key, value)| {
            key == "v" && !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
        })
}

/// Whether `url` can be a record's `pkarr`: an http(s) URL with a host,
/// as the SDK parses it to look servers up there (one it cannot parse
/// would be passed over without a word), in ASCII, and with none of what
/// the record's text gives a meaning to (`;` ends a field; `"` and `\`
/// are a zone file's quoting). What the record is written with and read
/// back with alike.
pub fn is_record_pkarr(url: &str) -> bool {
    is_relay_url(url)
        && url.is_ascii()
        && !url.contains([';', '"', '\\'])
        && url::Url::parse(url).is_ok_and(|parsed| parsed.host().is_some())
}

/// The one Spoolframe record among `records` (each a TXT record's joined
/// strings), read. Others are passed over.
pub fn select<S: AsRef<str>>(records: &[S]) -> Result<ConnectionDescriptor, SelectError> {
    let ours: Vec<&str> = records
        .iter()
        .map(AsRef::as_ref)
        .filter(|r| is_spoolframe(r))
        .collect();
    match ours.as_slice() {
        [] => Err(SelectError::NoRecord),
        [one] => Ok(parse(one)?),
        many => Err(SelectError::Several(many.len())),
    }
}

/// Read one Spoolframe record.
pub fn parse(text: &str) -> Result<ConnectionDescriptor, RecordError> {
    let text = unquoted(text);
    let mut seen: Vec<&str> = Vec::new();
    let (mut version, mut endpoint, mut pkarr) = (None, None, None);
    for field in fields(&text) {
        let (key, value) =
            key_value(field).ok_or_else(|| RecordError::NotKeyValue(field.to_owned()))?;
        if seen.contains(&key) {
            return Err(RecordError::DuplicateKey(key.to_owned()));
        }
        seen.push(key);
        match key {
            "v" => version = Some(value),
            "endpoint" => endpoint = Some(value),
            "pkarr" => pkarr = Some(value),
            // A later version's field: passed over.
            _ => {}
        }
    }
    match version {
        None => return Err(RecordError::NoVersion),
        Some(VERSION) => {}
        Some(other) => return Err(RecordError::UnsupportedVersion(other.to_owned())),
    }
    let endpoint = endpoint.ok_or(RecordError::NoEndpoint)?;
    let endpoint = crate::EndpointKey::from_hex(endpoint)
        .map_err(|_| RecordError::BadEndpoint(endpoint.to_owned()))?;
    let pkarr = match pkarr {
        Some(url) if is_record_pkarr(url) => Some(url.to_owned()),
        Some(url) => return Err(RecordError::BadPkarr(url.to_owned())),
        None => None,
    };
    Ok(ConnectionDescriptor { endpoint, pkarr })
}

impl ConnectionDescriptor {
    /// The record's text: `v=1;endpoint=…[;pkarr=…]`.
    pub fn record(&self) -> String {
        let mut text = format!("v={VERSION};endpoint={}", self.endpoint);
        if let Some(pkarr) = &self.pkarr {
            text.push_str(";pkarr=");
            text.push_str(pkarr);
        }
        text
    }

    /// A zone file's whole line for the record at `domain` ([`domain`]'s),
    /// with [`TESTING_TTL`]: `_spoolframe.<domain>. 300 IN TXT "…"`.
    pub fn zone_line(&self, domain: &str) -> String {
        format!(
            "{}. {TESTING_TTL} IN TXT {}",
            record_name(domain),
            self.zone_value()
        )
    }

    /// [`Self::record`] as a zone file writes it: quoted character
    /// strings of at most [`MAX_STRING`] bytes, space-separated.
    pub fn zone_value(&self) -> String {
        let text = self.record();
        let mut strings = Vec::new();
        let mut rest = text.as_str();
        while !rest.is_empty() {
            // A record read is ASCII, but one made by hand may not be: a
            // string never ends inside a character.
            let at = rest.floor_char_boundary(MAX_STRING);
            let (head, tail) = rest.split_at(at);
            strings.push(format!("\"{head}\""));
            rest = tail;
        }
        strings.join(" ")
    }
}

impl fmt::Display for ConnectionDescriptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.record())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "9e80325910d054d2b7f4f2e50bb5fa0fd197b71c58e7441a660ada1c3ee522d3";

    fn record(rest: &str) -> String {
        format!("v=1;endpoint={KEY}{rest}")
    }

    #[test]
    fn a_record_names_the_key_and_no_pkarr() {
        assert_eq!(
            parse(&record("")),
            Ok(ConnectionDescriptor {
                endpoint: KEY.parse().unwrap(),
                pkarr: None
            })
        );
    }

    #[test]
    fn a_record_names_a_pkarr_server() {
        let read = parse(&record(";pkarr=https://dns.iroh.link/pkarr")).unwrap();
        assert_eq!(read.pkarr.as_deref(), Some("https://dns.iroh.link/pkarr"));
    }

    /// A record split in character strings is read as one.
    #[test]
    fn a_records_strings_are_joined() {
        let text = record(";pkarr=https://dns.iroh.link/pkarr");
        let (a, b) = text.split_at(40);
        let joined = joined([a.as_bytes(), b.as_bytes()]);
        assert_eq!(parse(&joined), parse(&text));
    }

    /// A later version's field is passed over; spaces and a trailing ";"
    /// are nothing.
    #[test]
    fn unknown_keys_are_passed_over() {
        let read = parse(&format!(" v=1 ; endpoint={KEY} ; name=Den ; ")).unwrap();
        assert_eq!(read.endpoint.to_string(), KEY);
    }

    #[test]
    fn a_key_twice_is_refused() {
        assert_eq!(
            parse(&record(
                ";pkarr=https://a.example/;pkarr=https://b.example/"
            )),
            Err(RecordError::DuplicateKey("pkarr".into()))
        );
    }

    #[test]
    fn a_bad_endpoint_is_refused() {
        assert_eq!(
            parse("v=1;endpoint=abc"),
            Err(RecordError::BadEndpoint("abc".into()))
        );
        let not_hex = "z".repeat(64);
        assert_eq!(
            parse(&format!("v=1;endpoint={not_hex}")),
            Err(RecordError::BadEndpoint(not_hex))
        );
    }

    #[test]
    fn a_missing_endpoint_is_refused() {
        assert_eq!(parse("v=1"), Err(RecordError::NoEndpoint));
    }

    #[test]
    fn another_version_is_refused() {
        assert_eq!(
            parse(&format!("v=2;endpoint={KEY}")),
            Err(RecordError::UnsupportedVersion("2".into()))
        );
        assert_eq!(
            parse(&format!("endpoint={KEY}")),
            Err(RecordError::NoVersion)
        );
    }

    #[test]
    fn a_field_with_no_value_is_refused() {
        assert_eq!(
            parse(&record(";pkarr")),
            Err(RecordError::NotKeyValue("pkarr".into()))
        );
    }

    #[test]
    fn a_pkarr_that_is_no_url_is_refused() {
        assert_eq!(
            parse(&record(";pkarr=ftp://x")),
            Err(RecordError::BadPkarr("ftp://x".into()))
        );
    }

    /// A key in capitals is the same key.
    #[test]
    fn the_key_is_kept_lowercase() {
        let read = parse(&format!("v=1;endpoint={}", KEY.to_ascii_uppercase())).unwrap();
        assert_eq!(read.endpoint.to_string(), KEY);
    }

    /// A wildcard answers with the apex's SPF record beside ours: only
    /// ours counts.
    #[test]
    fn other_txt_records_beside_ours_are_passed_over() {
        let read = select(&["v=spf1 include:_spf.example ~all".to_owned(), record("")]).unwrap();
        assert_eq!(read.endpoint.to_string(), KEY);
    }

    /// Only an SPF record (a wildcard's) is no Spoolframe record, not a
    /// malformed one.
    #[test]
    fn an_spf_record_alone_is_no_record() {
        assert_eq!(select(&["v=spf1 -all"]), Err(SelectError::NoRecord));
        assert_eq!(select::<&str>(&[]), Err(SelectError::NoRecord));
    }

    /// Two Spoolframe records are ambiguous, even the same.
    #[test]
    fn several_records_are_refused() {
        assert_eq!(
            select(&[record(""), record("")]),
            Err(SelectError::Several(2))
        );
    }

    /// One bad record is told as what is wrong with it.
    #[test]
    fn the_one_record_is_read() {
        assert_eq!(
            select(&["v=1;endpoint=abc"]),
            Err(SelectError::Bad(RecordError::BadEndpoint("abc".into())))
        );
    }

    /// What the Server page offers to publish reads back as it.
    #[test]
    fn the_record_written_reads_back() {
        let descriptor = ConnectionDescriptor {
            endpoint: KEY.parse().unwrap(),
            pkarr: Some("https://dns.iroh.link/pkarr".into()),
        };
        assert_eq!(
            descriptor.zone_value(),
            format!("\"v=1;endpoint={KEY};pkarr=https://dns.iroh.link/pkarr\"")
        );
        assert_eq!(parse(&descriptor.record()), Ok(descriptor));
    }

    /// Spaces around `=` are nothing, in the first field as in any:
    /// the record is found, not passed over as no record.
    #[test]
    fn spaces_around_the_version_s_equals_are_nothing() {
        let text = format!("v = 1; endpoint = {KEY}");
        assert!(is_spoolframe(&text));
        assert_eq!(select(&[text]).unwrap().endpoint.to_string(), KEY);
    }

    /// A DNS provider that keeps a TXT value as pasted keeps the zone
    /// file's quotes: the record is read as its strings, joined.
    #[test]
    fn a_record_kept_with_its_quotes_is_read() {
        let descriptor = ConnectionDescriptor {
            endpoint: KEY.parse().unwrap(),
            pkarr: Some(format!("https://pkarr.example.org/{}", "a".repeat(300))),
        };
        let pasted = descriptor.zone_value();
        assert!(pasted.contains("\" \""), "{pasted}");
        assert_eq!(select(&[pasted]), Ok(descriptor.clone()));
        assert_eq!(
            select(&[format!("\"{}\"", descriptor.record())]),
            Ok(descriptor)
        );
    }

    /// What the record's text or a zone file's quoting gives a meaning
    /// to is no pkarr server, written or read: `;` would end the field.
    #[test]
    fn a_pkarr_with_the_record_s_own_characters_is_refused() {
        for url in [
            "https://pkarr.example/api;v=2",
            "https://pkarr.example/\"x",
            "https://pkarr.example/\\x",
        ] {
            assert!(!is_record_pkarr(url), "{url}");
        }
        assert_eq!(
            parse(&record(";pkarr=https://pkarr.example/\"x")),
            Err(RecordError::BadPkarr("https://pkarr.example/\"x".into()))
        );
        assert!(is_record_pkarr("https://dns.iroh.link/pkarr"));
    }

    /// What an operator types is the domain as DNS asks for it.
    #[test]
    fn a_typed_domain_is_trimmed_lowercased_and_loses_one_trailing_dot() {
        assert_eq!(domain(" SF.Example.com. \n"), Ok("sf.example.com".into()));
        assert_eq!(domain("bücher.example"), Ok("xn--bcher-kva.example".into()));
        assert_eq!(record_name("sf.example.com"), "_spoolframe.sf.example.com");
    }

    #[test]
    fn what_is_no_domain_is_refused_with_what_to_type() {
        assert_eq!(domain("  "), Err(DomainError::Empty));
        for typed in [
            "https://sf.example.com",
            "sf.example.com/path",
            "sf.example.com:443",
            "user@sf.example.com",
            "sf example.com",
            "sf.example.com..",
            "-sf.example.com",
            "sf_x.example.com",
            "[2001:db8::1]",
        ] {
            assert!(
                matches!(domain(typed), Err(DomainError::NotAName(_))),
                "{typed}"
            );
        }
        assert_eq!(
            domain("192.0.2.7"),
            Err(DomainError::Address("192.0.2.7".into()))
        );
        assert_eq!(
            domain("localhost"),
            Err(DomainError::OneLabel("localhost".into()))
        );
    }

    /// The name and value the Server page gives read back, as an app
    /// reads them, to what the server wrote.
    #[test]
    fn the_name_and_value_generated_read_back() {
        let descriptor = ConnectionDescriptor {
            endpoint: KEY.parse().unwrap(),
            pkarr: Some("https://dns.iroh.link/pkarr".into()),
        };
        let domain = domain("SF.example.com.").unwrap();
        assert_eq!(record_name(&domain), "_spoolframe.sf.example.com");
        assert_eq!(parse(&descriptor.record()), Ok(descriptor.clone()));
        let line = descriptor.zone_line(&domain);
        assert_eq!(
            line,
            format!(
                "_spoolframe.sf.example.com. 300 IN TXT \"v=1;endpoint={KEY};pkarr=https://dns.iroh.link/pkarr\""
            )
        );
        let quoted = line.split_once(" TXT ").unwrap().1;
        assert_eq!(select(&[quoted]), Ok(descriptor));
    }

    /// A pkarr URL the SDK could not parse would be passed over without a
    /// word, so the record is refused as malformed instead.
    #[test]
    fn a_pkarr_url_that_does_not_parse_is_refused() {
        for bad in [
            "https://host:bad/pkarr",
            "https://[::1/pkarr",
            "https://pkarr.exämple/",
        ] {
            assert_eq!(
                parse(&record(&format!(";pkarr={bad}"))),
                Err(RecordError::BadPkarr(bad.into())),
                "{bad}"
            );
        }
    }

    /// A descriptor made by hand with a long URL that is not ASCII is
    /// still written in strings of at most 255 bytes, none cut inside a
    /// character.
    #[test]
    fn a_long_record_is_never_cut_inside_a_character() {
        let descriptor = ConnectionDescriptor {
            endpoint: KEY.parse().unwrap(),
            pkarr: Some(format!("https://pkarr.example.org/{}", "é".repeat(200))),
        };
        let value = descriptor.zone_value();
        let strings: Vec<&str> = value.split("\" \"").map(|s| s.trim_matches('"')).collect();
        assert!(strings.iter().all(|s| s.len() <= MAX_STRING));
        assert_eq!(strings.concat(), descriptor.record());
    }

    /// A record past 255 bytes is written as several strings of at most
    /// 255, which join back to it.
    #[test]
    fn a_long_record_is_written_in_strings_of_255() {
        let descriptor = ConnectionDescriptor {
            endpoint: KEY.parse().unwrap(),
            pkarr: Some(format!("https://pkarr.example.org/{}", "a".repeat(300))),
        };
        let value = descriptor.zone_value();
        let strings: Vec<&str> = value.split("\" \"").map(|s| s.trim_matches('"')).collect();
        assert!(strings.len() > 1);
        assert!(strings.iter().all(|s| s.len() <= MAX_STRING));
        assert_eq!(parse(&joined(&strings)), Ok(descriptor));
    }
}
