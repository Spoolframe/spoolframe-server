//! The W3C `traceparent` an RPC request may carry
//! (`spoolframe_protocol::rpc::RpcRequest::trace`), so the server's span of it is a
//! child of the app's and one trace shows both (proposals 1/3 and 2/3,
//! library performance). Version `00` only:
//! `00-<32 hex trace id>-<16 hex span id>-<2 hex flags>`.
//!
//! Parsed strictly: anything else, an all-zero id among it, is no
//! parent, never an error, as a request is never refused for its
//! telemetry. No OpenTelemetry here: the server maps it to its tracer's
//! context, the SDK makes one from its own.

use std::fmt;

/// A request's place in a trace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraceParent {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    /// Whether the app records the trace: flag bit 0.
    pub sampled: bool,
}

/// Its length: `00-` and 32, 1, 16, 1 and 2 characters.
pub const LEN: usize = 55;

impl TraceParent {
    /// `text` as a traceparent, or `None` for anything but a valid
    /// version-`00` one with non-zero ids.
    pub fn parse(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        if bytes.len() != LEN || &bytes[..3] != b"00-" || bytes[35] != b'-' || bytes[52] != b'-' {
            return None;
        }
        let trace_id: [u8; 16] = hex(&bytes[3..35])?;
        let span_id: [u8; 8] = hex(&bytes[36..52])?;
        let [flags] = hex::<1>(&bytes[53..55])?;
        if trace_id == [0; 16] || span_id == [0; 8] {
            return None;
        }
        Some(Self {
            trace_id,
            span_id,
            sampled: flags & 1 == 1,
        })
    }
}

impl fmt::Display for TraceParent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("00-")?;
        for b in self.trace_id {
            write!(f, "{b:02x}")?;
        }
        f.write_str("-")?;
        for b in self.span_id {
            write!(f, "{b:02x}")?;
        }
        write!(f, "-{:02x}", u8::from(self.sampled))
    }
}

/// Lowercase hex only, as the W3C format has it.
fn hex<const N: usize>(text: &[u8]) -> Option<[u8; N]> {
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut out = [0; N];
    for (i, pair) in text.as_chunks::<2>().0.iter().enumerate() {
        out[i] = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    #[test]
    fn a_valid_traceparent_is_read_and_written_back_the_same() {
        let parent = TraceParent::parse(VALID).unwrap();
        assert!(parent.sampled);
        assert_eq!(
            parent.span_id,
            [0x00, 0xf0, 0x67, 0xaa, 0x0b, 0xa9, 0x02, 0xb7]
        );
        assert_eq!(parent.to_string(), VALID);
    }

    #[test]
    fn an_unsampled_one_says_so() {
        let unsampled = VALID.replace("-01", "-00");
        assert!(!TraceParent::parse(&unsampled).unwrap().sampled);
    }

    /// Anything but a valid version-00 traceparent is no parent: wrong
    /// length, version, separators, case, digits, or an all-zero id.
    #[test]
    fn anything_else_is_no_parent() {
        let zero_trace = format!("00-{}-00f067aa0ba902b7-01", "0".repeat(32));
        let zero_span = format!("00-4bf92f3577b34da6a3ce929d0e0e4736-{}-01", "0".repeat(16));
        for bad in [
            "",
            &VALID[..54],
            &format!("{VALID}0"),
            &VALID.replacen("00-", "ff-", 1),
            &VALID.replacen("00-", "01-", 1),
            &VALID.replace('-', "_"),
            &VALID.to_uppercase(),
            &VALID.replacen('4', "g", 1),
            &zero_trace,
            &zero_span,
        ] {
            assert_eq!(TraceParent::parse(bad), None, "{bad:?}");
        }
    }
}
