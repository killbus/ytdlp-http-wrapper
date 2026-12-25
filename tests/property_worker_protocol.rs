#![allow(clippy::unwrap_used, clippy::expect_used)]

//! R4 Part A property tests (design.md §4.4 Part A): the length-prefixed JSON
//! worker protocol must round-trip frames exactly across arbitrary transport
//! fragmentation, and must fail closed on truncated prefixes, truncated
//! payloads, oversized length headers, and malformed envelopes.

use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use proptest::prelude::*;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use ytdlp_http_wrapper::worker_protocol::{
    read_frame, write_frame, Frame, MessageType, ProtocolError, MAX_FRAME_BYTES, PROTOCOL_VERSION,
};

fn prop_config() -> ProptestConfig {
    ProptestConfig {
        cases: 128,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

const ALL_MESSAGE_TYPES: &[MessageType] = &[
    MessageType::Hello,
    MessageType::Ready,
    MessageType::Run,
    MessageType::Result,
    MessageType::Error,
    MessageType::Cancel,
    MessageType::Shutdown,
    MessageType::Ping,
    MessageType::Pong,
];

const REQUEST_ID_CHARACTERS: &[char] = &[
    'a', 'Z', '0', '9', '-', '_', '/', ':', ' ', '"', '\\', '\n', '\t', 'é', '中', '🙂',
];

const MESSAGE_TYPE_NAMES: &[&str] = &[
    "hello", "ready", "run", "result", "error", "cancel", "shutdown", "ping", "pong",
];

const UNKNOWN_ENVELOPE_KEYS: &[&str] = &["totally_unknown", "unexpected_extra", "zzz_extension"];

fn any_request_id() -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(REQUEST_ID_CHARACTERS), 1..=64)
        .prop_map(|characters| characters.into_iter().collect())
}

/// Arbitrary JSON limited to objects, arrays, strings, integers, booleans, and
/// null, with nesting bounded by `depth`.
fn any_json_value(depth: u32) -> BoxedStrategy<Value> {
    let string = prop::collection::vec(any::<char>(), 0..=8)
        .prop_map(|characters| characters.into_iter().collect::<String>())
        .boxed();
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(Value::from),
        string.prop_map(Value::String),
    ]
    .boxed();
    if depth == 0 {
        return leaf;
    }
    prop_oneof![
        4 => leaf,
        2 => prop::collection::vec(any_json_value(depth - 1), 0..=4)
            .prop_map(Value::Array)
            .boxed(),
        2 => prop::collection::hash_map("[a-zA-Z0-9_]{1,8}", any_json_value(depth - 1), 0..=4)
            .prop_map(|entries| Value::Object(entries.into_iter().collect()))
            .boxed(),
    ]
    .boxed()
}

/// An in-memory reader that replays a byte buffer in arbitrarily sized chunks
/// to force `read_frame` through fragmented transport reads. Once the chunk
/// schedule is exhausted, the remaining bytes are delivered in one read.
struct ChunkedAsyncReader {
    data: Vec<u8>,
    position: usize,
    chunk_sizes: VecDeque<usize>,
}

impl ChunkedAsyncReader {
    fn new(data: Vec<u8>, chunk_sizes: Vec<usize>) -> Self {
        Self {
            data,
            position: 0,
            chunk_sizes: chunk_sizes.into(),
        }
    }
}

impl AsyncRead for ChunkedAsyncReader {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let remaining = this.data.len() - this.position;
        if remaining == 0 || buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let take = this
            .chunk_sizes
            .pop_front()
            .unwrap_or(remaining)
            .min(remaining)
            .min(buf.remaining());
        let end = this.position + take;
        buf.put_slice(&this.data[this.position..end]);
        this.position = end;
        Poll::Ready(Ok(()))
    }
}

/// An in-memory sink that appends every written byte, standing in for the
/// writer side of the transport.
struct ByteSink(Vec<u8>);

impl AsyncWrite for ByteSink {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.get_mut().0.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// Encodes an envelope, prefixes it with its length, and returns the error
/// produced by reading it back through the fragmented transport.
async fn read_envelope_error(envelope: Value) -> ProtocolError {
    let encoded = serde_json::to_vec(&envelope).unwrap();
    let mut data = (encoded.len() as u32).to_be_bytes().to_vec();
    data.extend_from_slice(&encoded);
    let mut reader = ChunkedAsyncReader::new(data, vec![64]);
    read_frame(&mut reader)
        .await
        .expect_err("malformed envelope must fail closed")
}

proptest! {
    #![proptest_config(prop_config())]

    #[test]
    fn fragmented_round_trip_preserves_every_frame(
        message_type in prop::sample::select(ALL_MESSAGE_TYPES),
        request_id in any_request_id(),
        payload in any_json_value(3),
        chunk_sizes in prop::collection::vec(1_usize..=64, 1..=64),
    ) {
        let frame = Frame::new(message_type, request_id, payload).unwrap();
        let expected = frame.clone();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let mut sink = ByteSink(Vec::new());
            write_frame(&mut sink, &frame).await.unwrap();
            let mut reader = ChunkedAsyncReader::new(sink.0, chunk_sizes);
            let decoded = read_frame(&mut reader).await.unwrap();
            prop_assert_eq!(decoded.as_ref(), Some(&expected));
            prop_assert!(read_frame(&mut reader).await.unwrap().is_none());
            Ok(())
        })?;
    }

    #[test]
    fn truncated_prefix_fails_closed(prefix in prop::collection::vec(any::<u8>(), 1..=3)) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let mut reader = ChunkedAsyncReader::new(prefix, vec![64]);
            let error = read_frame(&mut reader).await.unwrap_err();
            prop_assert!(matches!(error, ProtocolError::TruncatedPrefix));
            Ok(())
        })?;
    }

    #[test]
    fn truncated_payload_fails_closed(
        length in 1_usize..=2048,
        ratio in 0_u32..=255,
        chunk_sizes in prop::collection::vec(1_usize..=64, 1..=64),
    ) {
        // ratio/256 keeps the partial payload strictly shorter than `length`
        // while still covering every count in 0..length.
        let partial_len = (ratio as usize * length) / 256;
        let mut data = (length as u32).to_be_bytes().to_vec();
        data.extend((0..partial_len).map(|index| (index % 251) as u8));

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let mut reader = ChunkedAsyncReader::new(data, chunk_sizes);
            let error = read_frame(&mut reader).await.unwrap_err();
            let matched = matches!(
                error,
                ProtocolError::TruncatedPayload { expected, received }
                    if expected == length && received == partial_len
            );
            prop_assert!(
                matched,
                "expected TruncatedPayload {{ expected: {length}, received: {partial_len} }}"
            );
            Ok(())
        })?;
    }

    #[test]
    fn oversized_length_header_is_rejected_before_allocation(
        length in (MAX_FRAME_BYTES as u32 + 1)..=u32::MAX,
    ) {
        let data = length.to_be_bytes().to_vec();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let mut reader = ChunkedAsyncReader::new(data, vec![64]);
            let error = read_frame(&mut reader).await.unwrap_err();
            let matched = matches!(
                error,
                ProtocolError::FrameTooLarge { length: reported, limit }
                    if reported == length as usize && limit == MAX_FRAME_BYTES
            );
            prop_assert!(matched, "expected FrameTooLarge for length {length}");
            Ok(())
        })?;
    }

    #[test]
    fn malformed_envelopes_fail_closed(
        wrong_version in any::<u32>().prop_filter(
            "version must differ from PROTOCOL_VERSION",
            |version| *version != PROTOCOL_VERSION,
        ),
        message_type_name in prop::sample::select(MESSAGE_TYPE_NAMES),
        unknown_key in prop::sample::select(UNKNOWN_ENVELOPE_KEYS),
        request_id in any_request_id(),
        payload in any_json_value(2),
    ) {
        let version_envelope = json!({
            "protocol_version": wrong_version,
            "message_type": message_type_name,
            "request_id": request_id.clone(),
            "payload": payload.clone(),
        });
        let empty_id_envelope = json!({
            "protocol_version": PROTOCOL_VERSION,
            "message_type": message_type_name,
            "request_id": "",
            "payload": payload.clone(),
        });
        let mut unknown_key_envelope = json!({
            "protocol_version": PROTOCOL_VERSION,
            "message_type": message_type_name,
            "request_id": request_id.clone(),
            "payload": payload.clone(),
        });
        unknown_key_envelope
            .as_object_mut()
            .unwrap()
            .insert(unknown_key.to_owned(), Value::Bool(true));

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let version_error = read_envelope_error(version_envelope).await;
            let version_matched = matches!(
                version_error,
                ProtocolError::VersionMismatch {
                    expected: PROTOCOL_VERSION,
                    actual: reported
                } if reported == wrong_version
            );
            prop_assert!(
                version_matched,
                "expected VersionMismatch {{ expected: {PROTOCOL_VERSION}, actual: {wrong_version} }}"
            );

            let empty_id_error = read_envelope_error(empty_id_envelope).await;
            prop_assert!(
                matches!(empty_id_error, ProtocolError::EmptyRequestId),
                "expected EmptyRequestId, got {empty_id_error}"
            );

            let unknown_key_error = read_envelope_error(unknown_key_envelope).await;
            prop_assert!(
                matches!(unknown_key_error, ProtocolError::Json(_)),
                "expected Json(_) for unknown top-level key, got {unknown_key_error}"
            );

            let frame = Frame::new(MessageType::Run, request_id.clone(), payload).unwrap();
            let other = format!("{request_id}!");
            let mismatch_error = frame.validate_request_id(&other).unwrap_err();
            let mismatch_matched = matches!(
                mismatch_error,
                ProtocolError::RequestIdMismatch { expected, actual: reported }
                    if expected == other && reported == request_id
            );
            prop_assert!(
                mismatch_matched,
                "expected RequestIdMismatch {{ expected: {other}, actual: {request_id} }}"
            );
            frame.validate_request_id(&request_id).unwrap();
            Ok(())
        })?;
    }
}
