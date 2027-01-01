use super::REMOTE_CONTROL_REASSEMBLED_MAX_BYTES;
use super::REMOTE_CONTROL_SEGMENT_COUNT_MAX;
use super::REMOTE_CONTROL_SEGMENT_MAX_BYTES;
use super::REMOTE_CONTROL_SEGMENT_TARGET_BYTES;
use crate::outgoing_message::ResponseBody;
use crate::transport::remote_control::protocol::ClientId;
use crate::transport::remote_control::protocol::ServerEnvelope;
use crate::transport::remote_control::protocol::ServerEvent;
use crate::transport::remote_control::protocol::StreamId;
use base64::Engine;
use std::io;
use std::io::ErrorKind;

const ENVELOPE_EXCEEDS_SEGMENT_SIZE: &str =
    "remote-control server envelope cannot fit within segment size limit";
const SEGMENT_COUNT_EXCEEDED: &str = "remote-control segment count exceeds maximum";

pub(in super::super) struct EncodedServerPayload {
    pub(in super::super) client_id: ClientId,
    pub(in super::super) stream_id: StreamId,
    pub(in super::super) seq_id: u64,
    pub(in super::super) segment_id: Option<usize>,
    pub(in super::super) payload: String,
}

/// Prepare display-only previews, then reject any still-oversized response
/// while its request still owns the bounded error path.
/// Keep this budget identical to the encoder's inner-message ceiling.
pub fn remote_control_response_size_error(
    response: &mut crate::outgoing_message::OutgoingResponse,
) -> Option<codex_app_server_protocol_types::JSONRPCErrorError> {
    // Remote routes always get a parsed body.
    if let ResponseBody::Parsed(result) = &mut response.result {
        super::super::preview::response(result);
    }
    let too_large = |response: &crate::outgoing_message::OutgoingResponse| {
        crate::transport::serialized_request_bytes_up_to(
            response,
            REMOTE_CONTROL_REASSEMBLED_MAX_BYTES,
        ) > REMOTE_CONTROL_REASSEMBLED_MAX_BYTES
    };
    // The first page with its cursor reaches every turn that the full list holds.
    if too_large(response)
        && let ResponseBody::Parsed(result) = &mut response.result
        && result.get("initialTurnsPage").is_some_and(|page| !page.is_null())
        && let Some(turns) = result.pointer_mut("/thread/turns")
    {
        *turns = serde_json::Value::Array(Vec::new());
    }
    too_large(response)
        .then(|| codex_app_server_protocol_types::JSONRPCErrorError {
            code: codex_app_server_protocol_types::INTERNAL_ERROR_CODE,
            message: "Response exceeds the Remote message size limit; request paginated history with thread/turns/list or thread/items/list, or resume with excludeTurns=true.".to_string(),
            data: Some(serde_json::json!({
                "reason": "responseTooLarge",
                "maxBytes": REMOTE_CONTROL_REASSEMBLED_MAX_BYTES,
            })),
        })
}

pub(in super::super) struct PreparedServerMessage {
    pub(in super::super) len: usize,
    pub(in super::super) bytes: Option<Vec<u8>>,
}

// Route and frame metadata (including the largest u64 sequence) can never
// exceed this upper bound. JSON escaping expands each input byte by at most six.
pub(in super::super) fn server_routing_bytes(client: &ClientId, stream: &StreamId) -> usize {
    client.0.len().saturating_add(stream.0.len()).saturating_mul(6).saturating_add(SERVER_ROUTING_OVERHEAD)
}

pub(in super::super) fn server_message_replay_segments(
    message_bytes: usize,
    client: &ClientId,
    stream: &StreamId,
) -> usize {
    if message_bytes.saturating_add(server_routing_bytes(client, stream))
        <= REMOTE_CONTROL_SEGMENT_MAX_BYTES
    {
        return 1;
    }
    if message_bytes > REMOTE_CONTROL_REASSEMBLED_MAX_BYTES {
        return REMOTE_CONTROL_SEGMENT_COUNT_MAX;
    }
    // A shorter actual sequence can only make a candidate fit earlier. If
    // worst-case routing fails, retain the old conservative reservation;
    // a shorter actual sequence may still allow encoding.
    let routing = ServerRouting {
        client_id: client,
        stream_id: stream,
        seq_id: u64::MAX,
    };
    segmented_layout(&routing, message_bytes)
        .map_or(REMOTE_CONTROL_SEGMENT_COUNT_MAX, |(_, count)| count)
}

const SERVER_ROUTING_OVERHEAD: usize = 256;

pub(in super::super) fn client_routing_fits(client: &ClientId, stream: Option<&StreamId>) -> bool {
    // An envelope without a stream ID may acquire a generated UUID stream ID. Bound the
    // escaped route before cloning identifiers or reserving replay capacity.
    let stream = stream.map_or("00000000-0000-0000-0000-000000000000", |id| id.0.as_str());
    // Longest Pong metadata (Unknown and the longest possible sequence).
    // Serializing the two identifiers as a tuple adds seven bytes beyond
    // their escaped contents. The encoder also checks the actual frame.
    const PONG_ROUTING_OVERHEAD: usize =
        br#"{"type":"pong","status":"unknown","client_id":"","stream_id":"","seq_id":18446744073709551615}"#.len();
    const TUPLE_OVERHEAD: usize = 7;
    let limit = REMOTE_CONTROL_SEGMENT_MAX_BYTES - PONG_ROUTING_OVERHEAD + TUPLE_OVERHEAD;
    let raw = client.0.len().saturating_add(stream.len());
    raw.saturating_mul(6).saturating_add(TUPLE_OVERHEAD) <= limit
        || (raw.saturating_add(TUPLE_OVERHEAD) <= limit
            && crate::transport::serialized_request_bytes_up_to(
                &(client.0.as_str(), stream),
                limit,
            ) <= limit)
}

#[derive(serde::Serialize)]
struct ServerRouting<'a> {
    client_id: &'a ClientId,
    stream_id: &'a StreamId,
    seq_id: u64,
}

pub(in super::super) fn encode_server_payloads_for_transport(
    envelope: ServerEnvelope,
    prepared: Option<PreparedServerMessage>,
    mut emit: impl FnMut(EncodedServerPayload, usize) -> io::Result<()>,
) -> io::Result<()> {
    let ServerEnvelope { event, client_id, stream_id, seq_id } = envelope;
    if !client_routing_fits(&client_id, Some(&stream_id)) {
        return Err(frame_size_error());
    }
    let routing = ServerRouting { client_id: &client_id, stream_id: &stream_id, seq_id };
    let mut emit_wire = |wire: String, segment_id, frame_count| {
        if wire.len() > REMOTE_CONTROL_SEGMENT_MAX_BYTES {
            return Err(frame_size_error());
        }
        emit(EncodedServerPayload {
            client_id: client_id.clone(),
            stream_id: stream_id.clone(),
            seq_id,
            segment_id,
            payload: wire,
        }, frame_count)
    };
    let message = match event {
        ServerEvent::ServerMessage { message } => message,
        event => {
            let segment_id = event.segment_id();
            let envelope = ServerEnvelope {
                event, client_id: client_id.clone(), stream_id: stream_id.clone(), seq_id,
            };
            return emit_wire(serde_json::to_string(&envelope).map_err(io::Error::other)?, segment_id, 1);
        }
    };
    let Some(PreparedServerMessage { len, bytes }) = prepared else {
        return Err(io::Error::new(ErrorKind::InvalidData, "missing remote-control server message length"));
    };
    if len > REMOTE_CONTROL_REASSEMBLED_MAX_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "remote-control server envelope exceeds reassembled size limit",
        ));
    }
    if bytes.as_ref().is_some_and(|bytes| bytes.len() != len) {
        return Err(prepared_size_error());
    }

    // Only a body that fits in one frame needs a contiguous, bounded buffer.
    // Preserve the ServerEnvelope field order for that representation.
    const PREFIX: &str = "{\"type\":\"server_message\",\"message\":";
    if len <= REMOTE_CONTROL_SEGMENT_MAX_BYTES {
        let route_json = serde_json::to_string(&routing).map_err(io::Error::other)?;
        let wire_len = PREFIX.len().saturating_add(len).saturating_add(route_json.len());
        if wire_len <= REMOTE_CONTROL_SEGMENT_MAX_BYTES {
            let mut wire = Vec::with_capacity(wire_len);
            wire.extend_from_slice(PREFIX.as_bytes());
            match bytes {
                Some(bytes) => wire.extend_from_slice(&bytes),
                None => serde_json::to_writer(&mut wire, &message).map_err(io::Error::other)?,
            }
            drop(message);
            if wire.len() != PREFIX.len() + len {
                return Err(prepared_size_error());
            }
            wire.push(b',');
            wire.extend_from_slice(&route_json.as_bytes()[1..]);
            return emit_wire(String::from_utf8(wire).map_err(io::Error::other)?, None, 1);
        }
    }

    // Preparation already serialized this immutable message to a bounded
    // counter before enqueue. Validate the exact wire layout before publishing.
    // The second serialization only retains a single raw chunk.
    let (chunk_size, segment_count) = segmented_layout(&routing, len)?;
    let mut emit_chunk = |segment_id, chunk: &[u8]| {
        let chunk = build_chunk_envelope(&routing, segment_id, segment_count, len, chunk)?;
        let wire = serde_json::to_string(&chunk).map_err(io::Error::other)?;
        emit_wire(wire, Some(segment_id), segment_count)
    };
    if let Some(raw) = bytes {
        drop(message);
        for (segment_id, chunk) in raw.chunks(chunk_size).enumerate() {
            emit_chunk(segment_id, chunk)?;
        }
    } else {
        let mut chunks = ChunkWriter {
            raw: Vec::with_capacity(chunk_size),
            chunk_size,
            expected: len,
            written: 0,
            segment_id: 0,
            emit_chunk: &mut emit_chunk,
        };
        serde_json::to_writer(&mut chunks, &message)
            .map_err(|error| io::Error::new(error.io_error_kind().unwrap_or(ErrorKind::InvalidData), error))?;
        drop(message);
        // Hold the terminal frame until serialization has succeeded and its
        // exact length agrees with the immutable prepared value.
        if chunks.written != len || chunks.raw.is_empty() {
            return Err(prepared_size_error());
        }
        (chunks.emit_chunk)(chunks.segment_id, &chunks.raw)?;
    }
    Ok(())
}

struct ChunkWriter<'a> {
    raw: Vec<u8>,
    chunk_size: usize,
    expected: usize,
    written: usize,
    segment_id: usize,
    emit_chunk: &'a mut dyn FnMut(usize, &[u8]) -> io::Result<()>,
}

impl io::Write for ChunkWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.expected - self.written {
            return Err(prepared_size_error());
        }
        let mut remaining = bytes;
        while !remaining.is_empty() {
            let take = remaining.len().min(self.chunk_size - self.raw.len());
            self.raw.extend_from_slice(&remaining[..take]);
            self.written += take;
            remaining = &remaining[take..];
            if self.raw.len() == self.chunk_size && self.written < self.expected {
                (self.emit_chunk)(self.segment_id, &self.raw)?;
                self.segment_id += 1;
                self.raw.clear();
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn prepared_size_error() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "remote-control message did not match its prepared length")
}

fn frame_size_error() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "remote-control server envelope exceeds segment size limit")
}

fn segmented_layout(envelope: &ServerRouting<'_>, message_size_bytes: usize) -> io::Result<(usize, usize)> {
    // Base64 is ASCII without JSON escapes. Measure routing once and
    // check candidate sizes with exact arithmetic before writing frames.
    let metadata_len = serde_json::to_vec(&build_chunk_envelope(envelope, 0, 1, message_size_bytes, &[])?)
        .map_err(io::Error::other)?.len() - 2;
    let chunk_len = |id: usize, count: usize, bytes: usize| {
        metadata_len + decimal_len(id) + decimal_len(count) + bytes.div_ceil(3) * 4
    };
    let minimal_segment_count =
        usize::min(message_size_bytes.max(1), REMOTE_CONTROL_SEGMENT_COUNT_MAX);
    if message_size_bytes == 0
        || chunk_len(0, minimal_segment_count, 1) > REMOTE_CONTROL_SEGMENT_MAX_BYTES
    {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            ENVELOPE_EXCEEDS_SEGMENT_SIZE,
        ));
    }

    let mut segment_count = usize::max(
        2,
        message_size_bytes.div_ceil(REMOTE_CONTROL_SEGMENT_TARGET_BYTES),
    );
    loop {
        let chunk_size = usize::max(1, message_size_bytes.div_ceil(segment_count));
        segment_count = message_size_bytes.div_ceil(chunk_size);
        // All non-final chunks have equal base64 length. Only the decimal
        // segment id changes their wire size, so check the largest full-chunk
        // id and the possibly shorter final chunk before allocating a frame.
        let last_id = segment_count - 1;
        if segment_count > REMOTE_CONTROL_SEGMENT_COUNT_MAX {
            return Err(io::Error::new(ErrorKind::InvalidData, SEGMENT_COUNT_EXCEEDED));
        }
        let full_chunks_fit = segment_count == 1
            || chunk_len(last_id - 1, segment_count, chunk_size) <= REMOTE_CONTROL_SEGMENT_MAX_BYTES;
        if full_chunks_fit
            && chunk_len(last_id, segment_count, message_size_bytes - last_id * chunk_size)
                <= REMOTE_CONTROL_SEGMENT_MAX_BYTES
        {
            return Ok((chunk_size, segment_count));
        }
        if chunk_size == 1 {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                ENVELOPE_EXCEEDS_SEGMENT_SIZE,
            ));
        }
        let next_segment_count = segment_count + 1;
        let next_chunk_size = usize::max(1, message_size_bytes.div_ceil(next_segment_count));
        segment_count = if next_chunk_size == chunk_size {
            // Skip only the repeated quotient, not all remaining chunk sizes.
            message_size_bytes.div_ceil(chunk_size - 1)
        } else {
            next_segment_count
        };
    }
}

fn decimal_len(value: usize) -> usize {
    value.checked_ilog10().unwrap_or(0) as usize + 1
}

fn build_chunk_envelope(
    envelope: &ServerRouting<'_>,
    segment_id: usize,
    segment_count: usize,
    message_size_bytes: usize,
    chunk: &[u8],
) -> io::Result<ServerEnvelope> {
    if segment_count > REMOTE_CONTROL_SEGMENT_COUNT_MAX {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            SEGMENT_COUNT_EXCEEDED,
        ));
    }
    Ok(ServerEnvelope {
        event: ServerEvent::ServerMessageChunk {
            segment_id,
            segment_count,
            message_size_bytes,
            message_chunk_base64: base64::engine::general_purpose::STANDARD.encode(chunk),
        },
        client_id: envelope.client_id.clone(),
        stream_id: envelope.stream_id.clone(),
        seq_id: envelope.seq_id,
    })
}
