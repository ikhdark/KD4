use super::protocol::ClientEnvelope;
use super::protocol::ClientEvent;
use super::protocol::ClientId;
use super::protocol::ServerEnvelope;
use super::protocol::ServerEvent;
use super::protocol::StreamId;
use base64::DecodeSliceError;
use base64::Engine;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::io::ErrorKind;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use sha2::Digest as _;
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
    prefix_cursor: Option<Arc<str>>,
    // Length and digest of the accepted first fragment; no second payload copy.
    prefix: Option<(usize, [u8; 32])>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ClientSegmentMetadata {
    seq_id: u64,
    segment_count: usize,
    message_size_bytes: usize,
}

// Exact relay delivery identities outlive logical sequence resets. Use fixed
// digests so a stalled frontier cannot retain arbitrary cursor payloads.
type CursorKey = [u8; 32];
const MAX_UNCOMMITTED_INBOUND_CURSORS: usize = 65_536;
const MAX_REJECTED_ROUTES: usize = 4096;

fn cursor_key(cursor: &str) -> CursorKey {
    sha2::Sha256::digest(cursor).into()
}

#[derive(Default)]
pub(super) struct InboundReplay {
    entries: HashMap<CursorKey, ReplayEntry>,
    seen: VecDeque<(usize, CursorKey)>,
    // Only tracker-owned initializes may reopen a stopped writer. Keep fixed
    // digests, separate from ordinary messages behind a stalled frontier.
    initializes: HashMap<CursorKey, (CursorKey, Option<CursorKey>)>,
}

struct ReplayEntry {
    admitted: Arc<AtomicBool>,
    seen: bool,
}

fn route_key(client: &ClientId, stream: &StreamId) -> CursorKey {
    let mut digest = sha2::Sha256::new();
    digest.update(client.0.len().to_be_bytes());
    digest.update(client.0.as_bytes());
    digest.update(stream.0.as_bytes());
    digest.finalize().into()
}

impl InboundReplay {
    pub(super) fn retire_initializes(&mut self) {
        self.initializes.clear();
    }

    pub(super) fn bind_initialize(&mut self, cursor: &str, client: &ClientId, stream: &StreamId, legacy: bool) {
        let cursor = cursor_key(cursor);
        if self.entries.contains_key(&cursor) {
            self.initializes.insert(cursor, (route_key(client, stream), legacy.then(|| cursor_key(&client.0))));
        }
    }

    pub(super) fn retire_route(&mut self, client: &ClientId, stream: Option<&StreamId>) {
        let route = stream.map(|stream| route_key(client, stream));
        let legacy = stream.is_none().then(|| cursor_key(&client.0));
        self.initializes.retain(|_, (key, alias)| {
            route != Some(*key) && (legacy.is_none() || legacy != *alias)
        });
    }

    fn start_socket(&mut self) {
        self.seen.clear();
        self.entries.retain(|_, entry| {
            entry.seen = false;
            entry.admitted.load(Ordering::Acquire)
        });
        self.initializes.retain(|key, _| self.entries.contains_key(key));
    }

    pub(super) fn observe(
        &mut self, cursor: &str, ordinal: usize, previous_ordinal: usize, initialize: bool,
    ) -> io::Result<bool> {
        let key = cursor_key(cursor);
        if let Some(entry) = self.entries.get_mut(&key) {
            let allow_replay = initialize && self.initializes.contains_key(&key);
            if !entry.seen {
                self.seen.push_back((if allow_replay { ordinal } else { previous_ordinal }, key));
                entry.seen = true;
            }
            return Ok(allow_replay);
        }
        if self.entries.len() == MAX_UNCOMMITTED_INBOUND_CURSORS {
            return Err(io::Error::new(ErrorKind::WouldBlock, "remote control uncommitted replay identity capacity exhausted"));
        }
        self.entries.insert(key, ReplayEntry {
            admitted: Arc::new(AtomicBool::new(false)),
            seen: true,
        });
        self.seen.push_back((ordinal, key));
        Ok(true)
    }

    pub(super) fn admission(&self, cursor: &str) -> Option<Arc<AtomicBool>> {
        self.entries.get(&cursor_key(cursor)).map(|entry| Arc::clone(&entry.admitted))
    }

    pub(super) fn commit(&mut self, ordinal: usize) {
        while self.seen.front().is_some_and(|(seen, _)| *seen <= ordinal) {
            if let Some((_, key)) = self.seen.pop_front() {
                self.entries.remove(&key);
                self.initializes.remove(&key);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct ClientSegmentReassembler {
    pub(super) replay: InboundReplay,
    rejected: HashMap<(ClientId, StreamId), (u64, Option<CursorKey>)>,
    // If even the small rejection ledger fills, treat orphan suffixes as
    // rejected instead of letting them restart unrelated accepted uploads.
    reject_orphan_suffixes: bool,
    assemblies: HashMap<(ClientId, StreamId), ClientSegmentAssembly>,
    // A socket can end after its last chunk but before application admission.
    // Retain completion custody across reconnect until the receive frontier commits.
    completed: HashMap<u64, CompletedClientAssembly>,
    next_completion_id: u64,
    reserved_bytes: usize,
}

struct CompletedClientAssembly {
    route: (ClientId, StreamId),
    metadata: ClientSegmentMetadata,
    prefix_cursor: Option<Arc<str>>,
    body: CompletedClientSegment,
    // Once a replay prefix has arrived on this socket, the global frontier
    // must not pass it until the terminal fragment arrives in wire order.
    replay_prefix_seen_at: Option<Instant>,
}

#[derive(Clone)]
pub(super) struct CompletedClientSegment {
    pub(super) id: u64,
    pub(super) raw: Arc<Vec<u8>>,
    pub(super) initialize_cursor: Option<Arc<str>>,
    pub(super) replaces_incomplete: bool,
}

pub(super) enum ClientSegmentObservation {
    Forward(Box<ClientEnvelope>),
    Reassembled(Box<ClientEnvelope>, CompletedClientSegment),
    Pending,
    Reject(Box<ClientEnvelope>),
    Discarded(Option<String>),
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

        // Sequence numbers can be reused across same-stream initialize. Only
        // reuse bytes for the same relay fragment, not matching size metadata.
        let cursor = envelope.cursor.as_deref();
        if let Some(cursor) = cursor
            && let Some(completed) = self.completed.values_mut().find(|completed| {
                completed.route.0 == envelope.client_id
                    && completed.route.1 == stream_id
                    && completed.metadata == metadata
                    && (if segment_id == 0 && segment_count > 1 {
                        completed.prefix_cursor.as_deref() == Some(cursor)
                    } else if segment_id + 1 == segment_count {
                        completed.body.initialize_cursor.as_deref() == Some(cursor)
                    } else {
                        completed.replay_prefix_seen_at.is_some()
                            && !self.assemblies.contains_key(&(envelope.client_id.clone(), stream_id.clone()))
                    })
            })
        {
            if segment_id + 1 < metadata.segment_count {
                if let Some(at) = &mut completed.replay_prefix_seen_at {
                    *at = Instant::now();
                } else {
                    completed.replay_prefix_seen_at = Some(Instant::now());
                }
                return ClientSegmentObservation::Pending;
            }
            completed.replay_prefix_seen_at = None;
            return ClientSegmentObservation::Reassembled(Box::new(envelope), completed.body.clone());
        }
        let now = Instant::now();
        let key = (envelope.client_id.clone(), stream_id.clone());
        let prefix_digest: Option<[u8; 32]> = (segment_id == 0)
            .then(|| sha2::Sha256::digest(message_chunk_base64.as_bytes()).into());
        let mut replaces_incomplete = false;
        if let Some(assembly) = self.assemblies.get_mut(&key) {
            if segment_id != 0 {
                if metadata.seq_id < assembly.metadata.seq_id
                    || (metadata.seq_id == assembly.metadata.seq_id
                        && segment_id < assembly.next_segment_id)
                {
                    return ClientSegmentObservation::Dropped;
                }
            } else if let Some((prefix_len, owned_digest)) = assembly.prefix {
                if metadata == assembly.metadata
                    && assembly.prefix_cursor.as_deref() == cursor
                    && prefix_digest == Some(owned_digest)
                {
                    if cursor.is_none() {
                        // Without a stable relay identity, the first bytes can
                        // match a new generation. Reconsume all later fragments
                        // instead of splicing in any previously retained bytes.
                        assembly.raw.truncate(prefix_len);
                        assembly.next_segment_id = 1;
                    }
                    return ClientSegmentObservation::Dropped;
                }
                if cursor.is_some() && assembly.prefix_cursor.as_deref() == cursor {
                    // A stable relay identity cannot denote two different
                    // first fragments. Do not pair either with a later suffix.
                    return ClientSegmentObservation::RestartRequired(Box::new(envelope));
                }
                replaces_incomplete = true;
            } else {
                replaces_incomplete = assembly.metadata != metadata;
            }
        }
        let prefix_cursor = envelope.cursor.as_deref().map(cursor_key);
        if let Some(&(rejected_seq, rejected_prefix)) = self.rejected.get(&key) {
            if segment_id == 0 {
                if rejected_seq == metadata.seq_id && rejected_prefix == prefix_cursor && prefix_cursor.is_some() {
                    return ClientSegmentObservation::Reject(Box::new(envelope));
                }
                self.rejected.remove(&key);
            } else if rejected_seq == metadata.seq_id {
                return ClientSegmentObservation::Discarded(envelope.cursor);
            }
        }
        if segment_id == 0 {
            for completed in self.completed.values_mut().filter(|completed| completed.route == key) {
                completed.replay_prefix_seen_at = None;
            }
        }
        if replaces_incomplete {
            // A segmented initialize can intentionally reset the generation.
            // Its completed body must prove that before it advances ingress.
            self.remove_assembly(&envelope.client_id, &stream_id);
        }
        if !self.assemblies.contains_key(&key) {
            if segment_id != 0 {
                return if self.reject_orphan_suffixes {
                    ClientSegmentObservation::Reject(Box::new(envelope))
                } else {
                    ClientSegmentObservation::RestartRequired(Box::new(envelope))
                };
            }
            if message_size_bytes
                > REMOTE_CONTROL_SEGMENT_ASSEMBLY_MAX_BYTES.saturating_sub(self.reserved_bytes)
                || self.assemblies.len() + self.completed.len()
                    >= REMOTE_CONTROL_SEGMENT_ASSEMBLY_MAX_COUNT
            {
                // Retire only the overloaded route and consume its suffixes;
                // retrying the same interleaved prefixes cannot free capacity.
                if self.rejected.len() < MAX_REJECTED_ROUTES {
                    self.rejected.insert(key, (metadata.seq_id, prefix_cursor));
                } else {
                    self.reject_orphan_suffixes = true;
                }
                return ClientSegmentObservation::Reject(Box::new(envelope));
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
                    prefix_cursor: None,
                    prefix: None,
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
                        if let Some(digest) = prefix_digest {
                            assembly.prefix_cursor = cursor.map(Arc::from);
                            assembly.prefix = Some((decoded_chunk_len, digest));
                        }
                        assembly.next_segment_id += 1;
                        assembly.last_chunk_seen_at = now;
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
                                id: self.next_completion_id,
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
                let prefix_cursor = self.assemblies.remove(&key).and_then(|assembly| assembly.prefix_cursor);
                self.next_completion_id += 1;
                self.completed.insert(
                    raw.id,
                    CompletedClientAssembly {
                        route: key,
                        metadata,
                        prefix_cursor,
                        body: raw.clone(),
                        replay_prefix_seen_at: None,
                    },
                );
                ClientSegmentObservation::Reassembled(Box::new(envelope), raw)
            }
        }
    }

    pub(super) fn has_incomplete(&self) -> bool {
        !self.assemblies.is_empty()
            || self.completed.values().any(|completed| completed.replay_prefix_seen_at.is_some())
    }

    pub(super) fn stream_has_incomplete(&self, client: &ClientId, stream: Option<&StreamId>) -> bool {
        let assembling = match stream {
            Some(stream) => self.assemblies.contains_key(&(client.clone(), stream.clone())),
            // A streamless legacy envelope may address this client's assigned stream.
            None => self.assemblies.keys().any(|(assembling_client, _)| client == assembling_client),
        };
        assembling || self.completed.values().any(|completed| {
            completed.replay_prefix_seen_at.is_some()
                && &completed.route.0 == client
                && stream.is_none_or(|stream| &completed.route.1 == stream)
        })
    }

    pub(super) fn chunk_activity(&self, route: &(ClientId, StreamId)) -> Option<Instant> {
        self.assemblies.get(route).filter(|assembly| assembly.next_segment_id != 0)
            .map(|assembly| assembly.last_chunk_seen_at)
    }

    pub(super) fn has_expired_assembly(&self) -> bool {
        let now = Instant::now();
        let expired = |at| now.duration_since(at) >= REMOTE_CONTROL_SEGMENT_ASSEMBLY_TIMEOUT;
        self.assemblies.values().any(|assembly| expired(assembly.last_chunk_seen_at))
            || self.completed.values().any(|completed| completed.replay_prefix_seen_at.is_some_and(expired))
    }

    pub(super) fn start_socket(&mut self) {
        self.replay.start_socket();
        self.completed.retain(|_, completed| {
            if completed.body.initialize_cursor.is_none() {
                // Without a stable terminal cursor, decode a fresh replay
                // instead of guessing which same-sequence body it represents.
                self.reserved_bytes -= completed.body.raw.len();
                return false;
            }
            completed.replay_prefix_seen_at = None;
            true
        });
    }

    pub(super) fn restart_incomplete(&mut self) {
        for (_, assembly) in self.assemblies.drain() {
            self.reserved_bytes -= assembly.metadata.message_size_bytes;
        }
    }

    pub(super) fn commit_completed(&mut self, id: u64) {
        if let Some(completed) = self.completed.remove(&id) {
            self.reserved_bytes -= completed.body.raw.len();
        }
    }

    pub(super) fn invalidate_incomplete_stream(&mut self, client_id: &ClientId, stream_id: &StreamId) {
        self.remove_assembly(client_id, stream_id);
    }

    pub(super) fn invalidate_stream(&mut self, client_id: &ClientId, stream_id: &StreamId) {
        self.remove_assembly(client_id, stream_id);
        // Retire the prefix, not the separately owned completed delivery.
        for completed in self.completed.values_mut() {
            if &completed.route.0 == client_id && &completed.route.1 == stream_id {
                completed.replay_prefix_seen_at = None;
            }
        }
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
    client.0.len().saturating_add(stream.0.len()).saturating_mul(6).saturating_add(SERVER_ROUTING_OVERHEAD)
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
    let routing = ServerRouting {
        client_id: client,
        stream_id: stream,
        seq_id: u64::MAX,
    };
    segmented_layout(&routing, message_bytes)
        .map_or(REMOTE_CONTROL_SEGMENT_COUNT_MAX, |(_, count)| count)
}

const SERVER_ROUTING_OVERHEAD: usize = 256;

pub(super) fn client_routing_fits(client: &ClientId, stream: Option<&StreamId>) -> bool {
    // Legacy envelopes may acquire a generated UUID stream ID. Bound the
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

pub(super) fn encode_server_payloads_for_transport(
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
    envelope: &ServerRouting<'_>,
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
