mod encode;

pub(super) use encode::EncodedServerPayload;
pub(super) use encode::PreparedServerMessage;
pub(super) use encode::client_routing_fits;
pub(super) use encode::encode_server_payloads_for_transport;
pub use encode::remote_control_response_size_error;
pub(super) use encode::server_message_replay_segments;
pub(super) use encode::server_routing_bytes;

use super::protocol::ClientEnvelope;
use super::protocol::ClientEvent;
use super::protocol::ClientId;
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
pub const REMOTE_CONTROL_REASSEMBLED_MAX_BYTES: usize = 100 * 1024 * 1024;
pub(super) const REMOTE_CONTROL_SEGMENT_COUNT_MAX: usize = 1024;
const REMOTE_CONTROL_SEGMENT_ASSEMBLY_MAX_COUNT: usize = 128;
const REMOTE_CONTROL_SEGMENT_ASSEMBLY_MAX_BYTES: usize = REMOTE_CONTROL_REASSEMBLED_MAX_BYTES;
pub(super) const REMOTE_CONTROL_SEGMENT_ASSEMBLY_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(10 * 60);

pub(super) const REMOTE_CONTROL_SEGMENT_TOO_LARGE: &str = "upload segment exceeds the size limit";
const UPLOAD_TOO_LARGE: &str = "upload exceeds the 100 MiB limit";
const UPLOAD_DAMAGED: &str = "upload segments do not add up to the announced message";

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

    pub(super) fn bind_initialize(&mut self, cursor: &str, client: &ClientId, stream: &StreamId, names_no_stream: bool) {
        let cursor = cursor_key(cursor);
        if self.entries.contains_key(&cursor) {
            self.initializes.insert(cursor, (route_key(client, stream), names_no_stream.then(|| cursor_key(&client.0))));
        }
    }

    pub(super) fn retire_route(&mut self, client: &ClientId, stream: Option<&StreamId>) {
        let route = stream.map(|stream| route_key(client, stream));
        let unnamed_stream_client = stream.is_none().then(|| cursor_key(&client.0));
        self.initializes.retain(|_, (key, alias)| {
            route != Some(*key) && (unnamed_stream_client.is_none() || unnamed_stream_client != *alias)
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
            return ClientSegmentObservation::Reject(Box::new(envelope));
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
            return ClientSegmentObservation::Reject(Box::new(envelope));
        };
        let too_large = segment_count > REMOTE_CONTROL_SEGMENT_COUNT_MAX
            || message_size_bytes > REMOTE_CONTROL_REASSEMBLED_MAX_BYTES;
        if too_large {
            warn!(
                client_id = envelope.client_id.0.as_str(),
                seq_id = metadata.seq_id,
                segment_id,
                segment_count,
                message_size_bytes,
                "refusing a remote-control upload over the size limit"
            );
            return self.refuse(envelope, UPLOAD_TOO_LARGE);
        }
        let invalid_reason = if segment_count == 0 {
            Some("segment count is zero")
        } else if segment_id >= segment_count {
            Some("segment id is outside segment count")
        } else if message_size_bytes == 0 {
            Some("message size is zero")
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
                self.remember_rejected(key, metadata.seq_id, prefix_cursor);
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
                                AssemblyUpdate::Refuse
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
                        AssemblyUpdate::Refuse
                    }
                    Err(err) => {
                        warn!(
                            client_id = envelope.client_id.0.as_str(),
                            "dropping segmented remote-control client envelope with invalid base64: {err}"
                        );
                        assembly.raw.truncate(chunk_start);
                        AssemblyUpdate::Refuse
                    }
                }
            }
        };

        match result {
            AssemblyUpdate::Pending => ClientSegmentObservation::Pending,
            AssemblyUpdate::Ignore => ClientSegmentObservation::Dropped,
            AssemblyUpdate::Restart => ClientSegmentObservation::RestartRequired(Box::new(envelope)),
            AssemblyUpdate::Refuse => self.refuse(envelope, UPLOAD_DAMAGED),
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

    fn remember_rejected(&mut self, route: (ClientId, StreamId), seq_id: u64, prefix: Option<CursorKey>) {
        if self.rejected.len() < MAX_REJECTED_ROUTES || self.rejected.contains_key(&route) {
            self.rejected.insert(route, (seq_id, prefix));
        } else {
            self.reject_orphan_suffixes = true;
        }
    }

    /// Ends an upload that can never complete and ignores the rest of it. Its
    /// request gets an error if the part that arrived names it; otherwise the
    /// client learns from the end of its stream.
    pub(super) fn refuse(&mut self, mut envelope: ClientEnvelope, problem: &str) -> ClientSegmentObservation {
        let (Some(seq_id), Some(stream_id)) = (envelope.seq_id, envelope.stream_id.clone()) else {
            return ClientSegmentObservation::Reject(Box::new(envelope));
        };
        let ClientEvent::ClientMessageChunk { segment_id, message_chunk_base64, .. } = &envelope.event else {
            return ClientSegmentObservation::Dropped;
        };
        let key = (envelope.client_id.clone(), stream_id);
        if *segment_id != 0 && self.rejected.get(&key).is_some_and(|(rejected, _)| *rejected == seq_id) {
            return ClientSegmentObservation::Discarded(envelope.cursor);
        }
        let assembly = self.assemblies.get(&key).filter(|assembly| assembly.metadata.seq_id == seq_id);
        let (request_id, prefix) = match assembly {
            Some(assembly) => (
                crate::transport::request_id_from_start(&assembly.raw),
                assembly.prefix_cursor.as_deref().map(cursor_key),
            ),
            None if *segment_id == 0 => (
                base64::engine::general_purpose::STANDARD
                    .decode(message_chunk_base64)
                    .ok()
                    .and_then(|start| crate::transport::request_id_from_start(&start)),
                envelope.cursor.as_deref().map(cursor_key),
            ),
            None => (None, None),
        };
        if assembly.is_some() {
            self.remove_assembly(&key.0, &key.1);
        }
        self.remember_rejected(key, seq_id, prefix);
        match request_id {
            Some(request_id) => {
                envelope.event = ClientEvent::InvalidMessage { request_id, problem: problem.to_string() };
                ClientSegmentObservation::Forward(Box::new(envelope))
            }
            None => ClientSegmentObservation::Reject(Box::new(envelope)),
        }
    }

    pub(super) fn has_incomplete(&self) -> bool {
        !self.assemblies.is_empty()
            || self.completed.values().any(|completed| completed.replay_prefix_seen_at.is_some())
    }

    pub(super) fn stream_has_incomplete(&self, client: &ClientId, stream: Option<&StreamId>) -> bool {
        let assembling = match stream {
            Some(stream) => self.assemblies.contains_key(&(client.clone(), stream.clone())),
            // An envelope without a stream ID may address this client's assigned stream.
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
    Refuse,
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
