//! The Server page's "Generate DNS discovery record" (RFC-003), apart from
//! the page: what its dialog shows for the server's answer, and the line
//! beside its button. The record itself is the server's (`dnsRecord`),
//! from the same code as the one apps read: the page writes none.

use spoolframe_admin_api::{DnsRecord, error_code};

use crate::logic::ApiError;

/// What the dialog shows after asking for a domain's record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// The record, to copy.
    Record(DnsRecord),
    /// What was typed is not a domain: the server's words, under the
    /// field, saying what to type.
    NotADomain(String),
    /// Something else went wrong.
    Failed(String),
}

/// The dialog's answer for the server's `result`.
pub fn answer(result: Result<DnsRecord, ApiError>) -> Answer {
    match result {
        Ok(record) => Answer::Record(record),
        Err(e) if e.code == error_code::INVALID_INPUT => Answer::NotADomain(e.message),
        Err(e) => Answer::Failed(e.explain()),
    }
}

/// The line beside the button: what apps do with the record, by what
/// `network.pkarr` is now.
pub fn summary(pkarr: Option<&str>) -> String {
    match pkarr {
        Some(pkarr) => format!(
            "Lets apps find this server by a domain you manage. They look up its addresses at {pkarr}."
        ),
        None => "Lets apps find this server by a domain you manage. network.pkarr is off, so the record gives only the key: apps need the server's addresses some other way.".into(),
    }
}

/// The TTL hint under the value.
pub fn ttl_hint(ttl: u32) -> String {
    format!(
        "TTL {ttl} seconds while you try it, so a change shows within minutes; longer once it works."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> DnsRecord {
        DnsRecord {
            domain: "sf.example.com".into(),
            name: "_spoolframe.sf.example.com".into(),
            value: "v=1;endpoint=ab".into(),
            ttl: 300,
            zone_line: "_spoolframe.sf.example.com. 300 IN TXT \"v=1;endpoint=ab\"".into(),
        }
    }

    fn refused(code: i32, message: &str) -> ApiError {
        ApiError {
            code,
            message: message.into(),
            data: None,
        }
    }

    #[test]
    fn a_record_is_shown_to_copy() {
        assert_eq!(answer(Ok(record())), Answer::Record(record()));
    }

    /// The server says what to type; the dialog shows it under the field.
    #[test]
    fn what_is_not_a_domain_is_shown_under_the_field_in_the_server_s_words() {
        let words = "\"https://x\" is not a domain: type only the name, such as sf.example.com, with no scheme, path or port";
        assert_eq!(
            answer(Err(refused(error_code::INVALID_INPUT, words))),
            Answer::NotADomain(words.into())
        );
    }

    #[test]
    fn another_failure_is_explained() {
        let failed = answer(Err(refused(
            error_code::UNAVAILABLE,
            "the server is starting: try again in a moment",
        )));
        assert!(matches!(failed, Answer::Failed(_)), "{failed:?}");
    }

    #[test]
    fn the_summary_says_where_apps_look_the_server_up() {
        assert!(
            summary(Some("https://dns.iroh.link/pkarr")).contains("https://dns.iroh.link/pkarr")
        );
        assert!(summary(None).contains("network.pkarr is off"));
    }

    #[test]
    fn the_ttl_hint_names_the_ttl() {
        assert!(ttl_hint(300).starts_with("TTL 300 seconds"));
    }
}
