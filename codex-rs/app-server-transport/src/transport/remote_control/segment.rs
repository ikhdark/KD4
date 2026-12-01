use super::protocol::ClientEnvelope;
use super::protocol::ClientEvent;
use super::protocol::ClientId;
use super::protocol::ServerEnvelope;
use super::protocol::ServerEvent;
use super::protocol::StreamId;
use base64::DecodeSliceError;
use base64::Engine;
use std::collections::HashMap;
use std::io;
use std::io::ErrorKind;
use std::sync::Arc;
use tokio::time::Instant;
use tracing::warn;

pub(super) const REMOTE_CONTROL_SEGMENT_TARGET_BYTES: usize = 100 * 1024;
pub(super) const REMOTE_CONTROL_SEGMENT_MAX_BYTES: usize = 150 * 1024;
pub(super) const REMOTE_CONTROL_REASSEMBLED_MAX_BYTES: usize = 100 * 1024 * 1024;
pub(super) const REMOTE_CONTROL_SEGMENT_COUNT_MAX: usize = 1024;
const REMOTE_CONTROL_SEGMENT_ASSEMBLY_MAX_COUNT: usize = 128;
const REMOTE_CONTROL_SEGMENT_ASSEMBLY_MAX_BYTES: usize = REMOTE_CONTROL_REASSEMBLED_MAX_BYTES;
pub(super) const REMOTE_CONTROL_SEGMENT_ASSEMBLY_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(10 * 60);

#[derive(Debug)]
struct ClientSegmentAssembly {
    metadata: ClientSegmentMetadata,
    raw: Vec<u8>,
    next_segment_id: usize,
    last_chunk_seen_at: Instant,
    replaces_incomplete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ClientSegmentMetadata {
    seq_id: u64,
    segment_count: usize,
    message_size_bytes: usize,
}

#[derive(Default)]
pub(super) struct ClientSegmentReassembler {
    assemblies: HashMap<(ClientId, StreamId), ClientSegmentAssembly>,
    // A socket can end after its last chunk but before application admission.
    // Retain completion custody across reconnect until the receive frontier commits.
    completed: HashMap<(ClientId, StreamId, u64), CompletedClientSegment>,
    reserved_bytes: usize,
}

#[derive(Clone)]
pub(super) struct CompletedClientSegment {
    pub(super) raw: Arc<Vec<u8>>,
    pub(super) initialize_cursor: Option<Arc<str>>,
    pub(super) replaces_incomplete: bool,
}

pub(super) enum ClientSegmentObservation {
    Forward(Box<ClientEnvelope>),
    Reassembled(Box<ClientEnvelope>, CompletedClientSegment),
    Pending,
    RestartRequired(Box<ClientEnvelope>),
    Dropped,
}

impl ClientSegmentReassembler {
    pub(super) fn observe(&mut self, envelope: ClientEnvelope) -> ClientSegmentObservation {
        let ClientEvent::ClientMessageChunk {
            segment_id,
            segment_count,
            message_size_bytes,
            message_chunk_base64,
        } = &envelope.event
        else {
            return ClientSegmentObservation::Forward(Box::new(envelope));
        };
        let segment_id = *segment_id;
        let segment_count = *segment_count;
        let message_size_bytes = *message_size_bytes;

        let Some(metadata) = ClientSegmentMetadata::from_envelope(&envelope) else {
            warn!(
                client_id = envelope.client_id.0.as_str(),
                stream_id = ?envelope.stream_id,
                segment_id,
                segment_count,
                message_size_bytes,
                "dropping segmented remote-control client envelope without seq_id"
            );
            return ClientSegmentObservation::Dropped;
        };
        let Some(stream_id) = envelope.stream_id.clone() else {
            warn!(
                client_id = envelope.client_id.0.as_str(),
                seq_id = metadata.seq_id,
                segment_id,
                segment_count,
                message_size_bytes,
                "dropping segmented remote-control client envelope without stream_id"
            );
            return ClientSegmentObservation::Dropped;
        };
        if let Some(raw) = self.completed.get(&(envelope.client_id.clone(), stream_id.clone(), metadata.seq_id)) {
            return ClientSegmentObservation::Reassembled(Box::new(envelope), raw.clone());
        }
        if self.should_ignore_chunk(&envelope.client_id, &stream_id, metadata.seq_id, segment_id) {
            return ClientSegmentObservation::Dropped;
        }
        let invalid_reason = if segment_count == 0 {
            Some("segment count is zero")
        } else if segment_count > REMOTE_CONTROL_SEGMENT_COUNT_MAX {
            Some("segment count exceeds limit")
        } else if segment_id >= segment_count {
            Some("segment id is outside segment count")
        } else if message_size_bytes == 0 {
            Some("message size is zero")
        } else if message_size_bytes > REMOTE_CONTROL_REASSEMBLED_MAX_BYTES {
            Some("message size exceeds limit")
        } else if message_chunk_base64.is_empty() {
            Some("segment payload is empty")
        } else {
            None
        };
        if let Some(reason) = invalid_reason {
            warn!(
                client_id = envelope.client_id.0.as_str(),
                stream_id = ?stream_id,
                seq_id = metadata.seq_id,
                segment_id,
                segment_count,
                message_size_bytes,
                max_segment_count = REMOTE_CONTROL_SEGMENT_COUNT_MAX,
                max_message_size_bytes = REMOTE_CONTROL_REASSEMBLED_MAX_BYTES,
                reason,
                "dropping invalid segmented remote-control client envelope"
            );
            // An invalid envelope does not forfeit a previously accepted prefix.
            return ClientSegmentObservation::Dropped;
        }

        let now = Instant::now();
        let key = (envelope.client_id.clone(), stream_id.clone());
        let replaces_incomplete = segment_id == 0
            && self.assemblies.get(&key).is_some_and(|assembly| assembly.metadata != metadata);
        if replaces_incomplete {
            // A segmented initialize can intentionally reset the generation.
            // Its completed body must prove that before it advances ingress.
            self.remove_assembly(&envelope.client_id, &stream_id);
        }
        if !self.assemblies.contains_key(&key) {
            if segment_id != 0 {
                return ClientSegmentObservation::RestartRequired(Box::new(envelope));
            }
            if message_size_bytes
                > REMOTE_CONTROL_SEGMENT_ASSEMBLY_MAX_BYTES.saturating_sub(self.reserved_bytes)
                || self.assemblies.len() + self.completed.len()
                    >= REMOTE_CONTROL_SEGMENT_ASSEMBLY_MAX_COUNT
            {
                // Never evict another stream's live prefix to admit this one.
                // The reader can restart from the committed relay frontier.
                return ClientSegmentObservation::RestartRequired(Box::new(envelope));
            }
            // Reserve the declared final size, not just the currently decoded
            // prefix. Independent streams share the existing aggregate ceiling.
            self.reserved_bytes += message_size_bytes;
            self.assemblies.insert(
                key.clone(),
                ClientSegmentAssembly {
                    metadata: metadata.clone(),
                    raw: Vec::new(),
                    next_segment_id: 0,
                    last_chunk_seen_at: now,
                    replaces_incomplete,
                },
            );
        }
        let result = {
            let Some(assembly) = self.assemblies.get_mut(&key) else {
                warn!(
                    client_id = envelope.client_id.0.as_str(),
                    "dropping segmented remote-control client envelope without assembly"
                );
                return ClientSegmentObservation::Dropped;
            };
            if metadata.seq_id < assembly.metadata.seq_id {
                AssemblyUpdate::Ignore
            } else if assembly.metadata != metadata {
                warn!(
                    client_id = envelope.client_id.0.as_str(),
                    "resetting segmented remote-control client envelope after metadata mismatch"
                );
                AssemblyUpdate::Restart
            } else if segment_id < assembly.next_segment_id {
                AssemblyUpdate::Pending
            } else if segment_id != assembly.next_segment_id {
                warn!(
                    client_id = envelope.client_id.0.as_str(),
                    "restarting after a missing remote-control client segment"
                );
                AssemblyUpdate::Restart
            } else {
                assembly.last_chunk_seen_at = now;
                let chunk_start = assembly.raw.len();
                let decoded_chunk_len = base64::decoded_len_estimate(message_chunk_base64.len());
                let chunk_end = usize::min(
                    message_size_bytes,
                    chunk_start.saturating_add(decoded_chunk_len),
                );
                assembly.raw.resize(chunk_end, 0);
                match base64::engine::general_purpose::STANDARD.decode_slice(
                    message_chunk_base64.as_bytes(),
                    &mut assembly.raw[chunk_start..],
                ) {
                    Ok(decoded_chunk_len) => {
                        assembly.raw.truncate(chunk_start + decoded_chunk_len);
                        assembly.next_segment_id += 1;
                        if assembly.next_segment_id < segment_count {
                            AssemblyUpdate::Pending
                        } else if assembly.raw.len() != message_size_bytes {
                            warn!(
                                client_id = envelope.client_id.0.as_str(),
                                "dropping reassembled remote-control client envelope with mismatched size"
                            );
                            if assembly.replaces_incomplete {
                                AssemblyUpdate::Restart
                            } else {
                                AssemblyUpdate::Drop
                            }
                        } else {
                            AssemblyUpdate::Complete(CompletedClientSegment {
                                raw: Arc::new(std::mem::take(&mut assembly.raw)),
                                initialize_cursor: envelope.cursor.as_deref().map(Arc::from),
                                replaces_incomplete: assembly.replaces_incomplete,
                            })
                        }
                    }
                    Err(DecodeSliceError::OutputSliceTooSmall) => {
                        warn!(
                            client_id = envelope.client_id.0.as_str(),
                            "dropping segmented remote-control client envelope after size overflow"
                        );
                        assembly.raw.truncate(chunk_start);
                        AssemblyUpdate::Ignore
                    }
                    Err(err) => {
                        warn!(
                            client_id = envelope.client_id.0.as_str(),
                            "dropping segmented remote-control client envelope with invalid base64: {err}"
                        );
                        assembly.raw.truncate(chunk_start);
                        AssemblyUpdate::Ignore
                    }
                }
            }
        };

        match result {
            AssemblyUpdate::Pending => ClientSegmentObservation::Pending,
            AssemblyUpdate::Ignore => ClientSegmentObservation::Dropped,
            AssemblyUpdate::Restart => ClientSegmentObservation::RestartRequired(Box::new(envelope)),
            AssemblyUpdate::Drop => {
                self.remove_assembly(&envelope.client_id, &stream_id);
                ClientSegmentObservation::Dropped
            }
            AssemblyUpdate::Complete(raw) => {
                // Transfer the reservation; completed bytes are still retained.
                self.assemblies.remove(&key);
                self.completed.insert((key.0, key.1, metadata.seq_id), raw.clone());
                ClientSegmentObservation::Reassembled(Box::new(envelope), raw)
            }
        }
    }

    pub(super) fn has_incomplete(&self) -> bool {
        !self.assemblies.is_empty()
    }

    pub(super) fn stream_has_incomplete(&self, client: &ClientId, stream: Option<&StreamId>) -> bool {
        match stream {
            Some(stream) => self.assemblies.contains_key(&(client.clone(), stream.clone())),
            // A streamless legacy envelope may address this client's assigned stream.
            None => self.assemblies.keys().any(|(assembling_client, _)| client == assembling_client),
        }
    }

    pub(super) fn has_expired_assembly(&self) -> bool {
        let now = Instant::now();
        self.assemblies.values().any(|assembly| {
            now.duration_since(assembly.last_chunk_seen_at) >= REMOTE_CONTROL_SEGMENT_ASSEMBLY_TIMEOUT
        })
    }

    pub(super) fn restart_incomplete(&mut self) {
        for (_, assembly) in self.assemblies.drain() {
            self.reserved_bytes -= assembly.metadata.message_size_bytes;
        }
    }

    pub(super) fn commit_completed(&mut self, client_id: &ClientId, stream_id: &StreamId, seq_id: u64) {
        if let Some(completed) = self.completed.remove(&(client_id.clone(), stream_id.clone(), seq_id)) {
            self.reserved_bytes -= completed.raw.len();
        }
    }

    pub(super) fn invalidate_incomplete_stream(&mut self, client_id: &ClientId, stream_id: &StreamId) {
        self.remove_assembly(client_id, stream_id);
    }

    pub(super) fn invalidate_stream(&mut self, client_id: &ClientId, stream_id: &StreamId) {
        self.remove_assembly(client_id, stream_id);
        self.completed.retain(|(client, stream, _), completed| {
            if client == client_id && stream == stream_id {
                self.reserved_bytes -= completed.raw.len();
                false
            } else { true }
        });
    }

    pub(super) fn should_ignore_chunk(
        &self,
        client_id: &ClientId,
        stream_id: &StreamId,
        seq_id: u64,
        segment_id: usize,
    ) -> bool {
        self.assemblies
            .get(&(client_id.clone(), stream_id.clone()))
            .is_some_and(|assembly| {
                (seq_id < assembly.metadata.seq_id && segment_id != 0)
                    || (seq_id == assembly.metadata.seq_id && segment_id < assembly.next_segment_id)
            })
    }

    fn remove_assembly(&mut self, client_id: &ClientId, stream_id: &StreamId) {
        if let Some(assembly) = self
            .assemblies
            .remove(&(client_id.clone(), stream_id.clone()))
        {
            self.reserved_bytes -= assembly.metadata.message_size_bytes;
        }
    }

}

enum AssemblyUpdate {
    Pending,
    Ignore,
    Restart,
    Drop,
    Complete(CompletedClientSegment),
}

impl ClientSegmentMetadata {
    fn from_envelope(envelope: &ClientEnvelope) -> Option<Self> {
        let ClientEvent::ClientMessageChunk {
            segment_count,
            message_size_bytes,
            ..
        } = &envelope.event
        else {
            return None;
        };
        Some(Self {
            seq_id: envelope.seq_id?,
            segment_count: *segment_count,
            message_size_bytes: *message_size_bytes,
        })
    }
}



pub(super) struct EncodedServerPayload {
    pub(super) client_id: ClientId,
    pub(super) stream_id: StreamId,
    pub(super) seq_id: u64,
    pub(super) segment_id: Option<usize>,
    pub(super) payload: String,
}

/// Prepare display-only previews, then reject any still-oversized response
/// while its request still owns the bounded error path.
/// Keep this budget identical to the encoder's inner-message ceiling.
pub fn remote_control_response_size_error(
    response: &mut crate::outgoing_message::OutgoingResponse,
) -> Option<codex_app_server_protocol_types::JSONRPCErrorError> {
    super::preview::response(&mut response.result);
    (crate::transport::serialized_request_bytes_up_to(
        response,
        REMOTE_CONTROL_REASSEMBLED_MAX_BYTES,
    ) > REMOTE_CONTROL_REASSEMBLED_MAX_BYTES)
        .then(|| codex_app_server_protocol_types::JSONRPCErrorError {
            code: -32603,
            message: "Response exceeds the Remote message size limit; request paginated history with thread/turns/list or thread/items/list, or resume with excludeTurns=true.".to_string(),
            data: Some(serde_json::json!({
                "reason": "responseTooLarge",
                "maxBytes": REMOTE_CONTROL_REASSEMBLED_MAX_BYTES,
            })),
        })
}

pub(super) struct PreparedServerMessage {
    pub(super) len: usize,
    pub(super) bytes: Option<Vec<u8>>,
}

// Route and frame metadata (including the largest u64 sequence) can never
// exceed this upper bound. JSON escaping expands each input byte by at most six.
pub(super) fn server_routing_bytes(client: &ClientId, stream: &StreamId) -> usize {
    client.0.len().saturating_add(stream.0.len()).saturating_mul(6).saturating_add(256)
}

pub(super) fn server_message_replay_segments(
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
    let routing = ServerEnvelope {
        event: ServerEvent::Pong { status: super::protocol::PongStatus::Unknown },
        client_id: client.clone(),
        stream_id: stream.clone(),
        seq_id: u64::MAX,
    };
    segmented_layout(&routing, message_bytes)
        .map_or(REMOTE_CONTROL_SEGMENT_COUNT_MAX, |(_, count)| count)
}

pub(super) fn encode_server_payloads_for_transport(
    envelope: ServerEnvelope,
    prepared: Option<PreparedServerMessage>,
    mut emit: impl FnMut(EncodedServerPayload, usize) -> io::Result<()>,
) -> io::Result<()> {
    let payload = |payload, segment_id| EncodedServerPayload {
        segment_id,
        client_id: envelope.client_id.clone(),
        stream_id: envelope.stream_id.clone(),
        seq_id: envelope.seq_id,
        payload,
    };
    let ServerEvent::ServerMessage { message } = &envelope.event else {
        return emit(
            payload(
                serde_json::to_string(&envelope).map_err(io::Error::other)?,
                envelope.event.segment_id(),
            ),
            1,
        );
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
    let raw = match bytes {
        Some(bytes) => bytes,
        None => {
            struct ExactMessage {
                bytes: Vec<u8>,
                limit: usize,
            }
            impl io::Write for ExactMessage {
                fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                    if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
                        return Err(io::Error::new(ErrorKind::InvalidData, "remote-control message exceeded its prepared length"));
                    }
                    self.bytes.extend_from_slice(bytes);
                    Ok(bytes.len())
                }

                fn flush(&mut self) -> io::Result<()> {
                    Ok(())
                }
            }
            let mut raw = ExactMessage { bytes: Vec::with_capacity(len), limit: len };
            serde_json::to_writer(&mut raw, message)
                .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
            raw.bytes
        }
    };
    if raw.len() != len {
        return Err(io::Error::new(ErrorKind::InvalidData, "remote-control message did not match its prepared length"));
    }

    // Keep the ServerEnvelope wire representation. Serialize the routing
    // fields with serde, and embed the validated inner JSON without re-encoding.
    const PREFIX: &str = "{\"type\":\"server_message\",\"message\":";
    #[derive(serde::Serialize)]
    struct Routing<'a> {
        client_id: &'a ClientId,
        stream_id: &'a StreamId,
        seq_id: u64,
    }
    // Even an empty routing object cannot fit once the body alone exceeds the
    // frame limit, so don't allocate a full outer envelope for large messages.
    if len <= REMOTE_CONTROL_SEGMENT_MAX_BYTES {
        let routing = serde_json::to_string(&Routing {
            client_id: &envelope.client_id,
            stream_id: &envelope.stream_id,
            seq_id: envelope.seq_id,
        }).map_err(io::Error::other)?;
        let wire_len = PREFIX.len().saturating_add(len).saturating_add(routing.len());
        if wire_len <= REMOTE_CONTROL_SEGMENT_MAX_BYTES {
            let raw = std::str::from_utf8(&raw).map_err(io::Error::other)?;
            let mut wire = String::with_capacity(wire_len);
            wire.push_str(PREFIX);
            wire.push_str(raw);
            wire.push(',');
            wire.push_str(&routing[1..]);
            return emit(payload(wire, None), 1);
        }
    }

    // Validate the exact wire-size layout before publishing the first chunk.
    // Once validated, each chunk can enter bounded replay custody independently.
    let (chunk_size, segment_count) = segmented_layout(&envelope, len)?;
    for (segment_id, chunk) in raw.chunks(chunk_size).enumerate() {
        let chunk = build_chunk_envelope(&envelope, segment_id, segment_count, len, chunk)?;
        let wire = serde_json::to_string(&chunk).map_err(io::Error::other)?;
        emit(payload(wire, Some(segment_id)), segment_count)?;
    }
    Ok(())
}

fn segmented_layout(envelope: &ServerEnvelope, message_size_bytes: usize) -> io::Result<(usize, usize)> {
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
            "remote-control server envelope cannot fit within segment size limit",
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
            return Err(io::Error::new(ErrorKind::InvalidData, "remote-control segment count exceeds maximum"));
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
                "remote-control server envelope cannot fit within segment size limit",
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
    envelope: &ServerEnvelope,
    segment_id: usize,
    segment_count: usize,
    message_size_bytes: usize,
    chunk: &[u8],
) -> io::Result<ServerEnvelope> {
    if segment_count > REMOTE_CONTROL_SEGMENT_COUNT_MAX {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "remote-control segment count exceeds maximum",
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
