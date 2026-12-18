//! The diagnostics test that needs the envelope, so it stays here while
//! the report lives in spoolframe-protocol-types.

use crate::codec::{MAX_FRAME, encode};
use crate::diagnostics::*;
use crate::rpc::{Operation, RpcRequest};
use crate::{Request, RequestEnvelope, SessionId};

/// Every part at its limit still fits in one request frame, with its
/// session and operation: the limits are below the frame's.
#[test]
fn a_report_at_every_limit_fits_one_frame() {
    let field = "f".repeat(MAX_FIELD_BYTES);
    let full = DiagnosticsReport {
        device_model: field.clone(),
        os_name: field.clone(),
        os_version: field.clone(),
        app_name: field.clone(),
        app_version: field,
        log: "l".repeat(MAX_LOG_BYTES),
        note: Some("n".repeat(MAX_NOTE_BYTES)),
    };
    assert_eq!(full.refusal(), None);
    let wire = RpcRequest {
        envelope: RequestEnvelope {
            session: Some(SessionId::from("0".repeat(64))),
            request: Request::SendDiagnostics { report: full },
        },
        operation: Some(Operation {
            id: crate::OperationId::from("0".repeat(64)),
            instance: crate::InstanceId::from("0".repeat(64)),
            expires_at_ms: u64::MAX,
        }),
        expected_revision: Some(u64::MAX),
        trace: Some(format!("00-{}-{}-01", "f".repeat(32), "f".repeat(16))),
    };
    let len = encode(&wire).unwrap().len();
    assert!(len <= MAX_FRAME as usize, "{len} bytes");
}
