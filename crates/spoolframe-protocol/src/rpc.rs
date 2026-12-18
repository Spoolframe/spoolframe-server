//! The RPC stream of `spoolframe/client/1`. Every request goes in this
//! wrapper: a peer that does not know it fails to decode the request, so
//! it never loses the wrapper's guarantees without notice.

use crate::{PlaybackHandle, RequestEnvelope, Response};
use serde::{Deserialize, Serialize};

/// A process incarnation and its clock at the time of the reply. Operation
/// expiry uses this clock, not the client's wall clock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInstance {
    pub id: crate::InstanceId,
    pub time_ms: u64,
}

/// One invocation, retained across transport retries. An expired invocation
/// or one from another server incarnation must never execute again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operation {
    pub id: crate::OperationId,
    pub instance: crate::InstanceId,
    pub expires_at_ms: u64,
}

pub const OPERATION_WINDOW_MS: u64 = 15 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcRequest {
    pub envelope: RequestEnvelope,
    pub operation: Option<Operation>,
    pub expected_revision: Option<u64>,
    /// The trace this request is part of, as a W3C `traceparent`
    /// (`00-<trace id>-<span id>-<flags>`), so the server's span of it
    /// is a child of the app's. Telemetry only: never an operation's
    /// identity, never authority. Left out when absent, and ignored by a
    /// server that does not know it, so either side may be older. A
    /// server ignores one that is not a valid traceparent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybackRevision {
    pub handle: PlaybackHandle,
    pub revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcReply {
    pub response: Response,
    pub playback: Option<PlaybackRevision>,
}

impl From<Response> for RpcReply {
    fn from(response: Response) -> Self {
        Self {
            response,
            playback: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcResponse {
    pub server: ServerInstance,
    pub reply: RpcReply,
}

#[cfg(test)]
mod tests {
    //! Mandatory revision-2 envelopes and bounded multipart replies.
    use crate::codec::{self, CodecError, MAX_FRAME, MAX_REPLY};
    use crate::rpc::{RpcRequest, RpcResponse, ServerInstance};
    use crate::{Reply, Request, RequestEnvelope, Response};

    #[test]
    fn a_revision_one_envelope_is_not_a_revision_two_request() {
        let old = RequestEnvelope {
            session: None,
            request: Request::Ping,
        };
        assert!(codec::decode::<RpcRequest>(&codec::encode(&old).unwrap()).is_err());
    }

    const TRACE: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    fn ping(trace: Option<&str>) -> RpcRequest {
        RpcRequest {
            envelope: RequestEnvelope {
                session: None,
                request: Request::Ping,
            },
            operation: None,
            expected_revision: None,
            trace: trace.map(str::to_owned),
        }
    }

    /// A request as a server before `trace` reads it.
    #[derive(serde::Deserialize)]
    struct Before {
        #[expect(dead_code, reason = "decoded only to show it still decodes")]
        envelope: RequestEnvelope,
        operation: Option<super::Operation>,
        expected_revision: Option<u64>,
    }

    /// An app that sends its trace still reaches a server that does not
    /// know the field: it decodes the request as before.
    #[test]
    fn a_request_with_a_trace_decodes_where_trace_is_unknown() {
        let bytes = codec::encode(&ping(Some(TRACE))).unwrap();
        let before: Before = codec::decode(&bytes).unwrap();
        assert!(before.operation.is_none() && before.expected_revision.is_none());
    }

    /// An app that sends no trace, an older one, decodes with none, and
    /// writes no `trace` key at all.
    #[test]
    fn a_request_without_a_trace_has_none_and_no_key() {
        let bytes = codec::encode(&ping(None)).unwrap();
        assert_eq!(codec::decode::<RpcRequest>(&bytes).unwrap().trace, None);
        assert_eq!(codec::rpc_trace(&bytes), None);
        let tree: ciborium::Value = codec::decode(&bytes).unwrap();
        let keys: Vec<_> = tree
            .as_map()
            .unwrap()
            .iter()
            .filter_map(|(k, _)| k.as_text())
            .collect();
        assert!(!keys.contains(&"trace"), "{keys:?}");
    }

    /// The server reads the trace from the frame before decoding it; a
    /// value that is not a traceparent reads as none.
    #[test]
    fn the_trace_is_read_from_the_frame_before_the_decode() {
        let bytes = codec::encode(&ping(Some(TRACE))).unwrap();
        assert_eq!(codec::rpc_trace(&bytes).unwrap().to_string(), TRACE);
        let bad = codec::encode(&ping(Some("not a traceparent"))).unwrap();
        assert_eq!(codec::rpc_trace(&bad), None);
        assert!(codec::decode::<RpcRequest>(&bad).is_ok(), "never refused");
    }

    #[tokio::test]
    async fn a_large_reply_round_trips_across_bounded_chunks() {
        let reply = RpcResponse {
            server: ServerInstance {
                id: "process".into(),
                time_ms: 1,
            },
            reply: Response::Ok(Reply::Manifest {
                text: "x".repeat(MAX_FRAME as usize * 2),
            })
            .into(),
        };
        let mut bytes = Vec::new();
        codec::write_reply(&mut bytes, &reply).await.unwrap();
        let mut offset = 8;
        while offset < bytes.len() {
            let length = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap());
            assert!(length > 0 && length <= MAX_FRAME);
            offset += 4 + length as usize;
        }
        assert_eq!(offset, bytes.len());
        assert_eq!(
            codec::read_reply::<_, RpcResponse>(&mut bytes.as_slice())
                .await
                .unwrap(),
            reply
        );
    }

    /// Review 2026-10-12: the whole announced length was reserved as soon
    /// as it was read, so a reply announcing 64 MiB and sending 100 bytes
    /// held 64 MiB.
    #[tokio::test]
    async fn a_reply_that_stalls_holds_little_more_than_what_arrived() {
        use std::future::Future;
        use std::task::{Context, Waker};
        use tokio::io::AsyncWriteExt;
        let (mut reader, mut writer) = tokio::io::duplex(1 << 16);
        // The largest reply announced, and 100 bytes of its first frame
        // sent. The writer stays open: the read waits for the rest.
        let head = [
            (MAX_REPLY as u64).to_be_bytes().as_slice(),
            MAX_FRAME.to_be_bytes().as_slice(),
            &[0; 100],
        ]
        .concat();
        writer.write_all(&head).await.unwrap();
        let mut bytes = Vec::new();
        {
            let read = std::pin::pin!(codec::read_reply_bytes(&mut reader, &mut bytes, MAX_REPLY));
            // One poll reads all that was sent, then waits.
            let polled = read.poll(&mut Context::from_waker(Waker::noop()));
            assert!(polled.is_pending());
        }
        assert!(
            bytes.capacity() <= 64 << 10,
            "{} bytes held for 100 received",
            bytes.capacity()
        );
        drop(writer);
    }

    #[tokio::test]
    async fn oversized_and_malformed_replies_are_refused_before_allocation_or_decode() {
        for length in [0, MAX_REPLY as u64 + 1, u64::MAX] {
            assert!(matches!(
                codec::read_reply::<_, Response>(&mut length.to_be_bytes().as_slice()).await,
                Err(CodecError::TooLarge { .. })
            ));
        }
        for (length, chunk) in [(10u64, 0u32), (10, 11), (MAX_REPLY as u64, MAX_FRAME + 1)] {
            let bytes = [
                length.to_be_bytes().as_slice(),
                chunk.to_be_bytes().as_slice(),
            ]
            .concat();
            assert!(matches!(
                codec::read_reply::<_, Response>(&mut bytes.as_slice()).await,
                Err(CodecError::BadChunk { .. })
            ));
        }
        let truncated = [
            10u64.to_be_bytes().as_slice(),
            10u32.to_be_bytes().as_slice(),
            b"short",
        ]
        .concat();
        assert!(matches!(
            codec::read_reply::<_, Response>(&mut truncated.as_slice()).await,
            Err(CodecError::Io(_))
        ));
        let mut bytes = Vec::new();
        assert!(matches!(
            codec::write_reply(&mut bytes, &"x".repeat(MAX_REPLY + 1)).await,
            Err(CodecError::TooLarge { .. })
        ));
        assert!(bytes.is_empty());
    }
}
