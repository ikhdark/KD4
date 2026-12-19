use std::io::Write;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::time::Instant;

use codex_api::ResponsesApiRequest;
use codex_api::ResponsesInput;
use codex_protocol::models::ResponseItem;
use codex_turn_timing::TurnTimingState;
use sha2::Digest;
use sha2::Sha256;
use tokio_util::sync::CancellationToken;

// Keep the established Lite diagnostic format ["", input, null, text] so
// the hash and token estimates remain comparable. Only input and text vary.
pub(super) const LOGICAL_PROMPT_HEAD: &[u8] = b"[\"\",";
pub(super) const LOGICAL_PROMPT_SEPARATOR: &[u8] = b",null,";
pub(super) const LOGICAL_PROMPT_TAIL: &[u8] = b"]";
pub(super) const LOGICAL_PROMPT_FRAMING_BYTES: usize =
    LOGICAL_PROMPT_HEAD.len() + LOGICAL_PROMPT_SEPARATOR.len() + LOGICAL_PROMPT_TAIL.len();

type PreviousPrefix = Mutex<Option<(u64, Arc<Prefix>)>>;

/// Only the preceding logical request in this turn. This is measurement state,
/// not proof of a dispatch or authority to reuse a provider response ID.
#[derive(Default)]
pub(super) struct LogicalContextHash {
    previous: Arc<PreviousPrefix>,
    next_sequence: u64,
}

struct Prefix {
    input: ResponsesInput,
    /// Hash state before closing the input array, so appends can extend it.
    writer: HashWriter,
}

#[derive(Clone, Default)]
struct HashWriter {
    hash: Sha256,
    bytes: u64,
    cancellation: CancellationToken,
}

impl HashWriter {
    fn feed(&mut self, bytes: &[u8]) {
        self.hash.update(bytes);
        self.bytes = self.bytes.saturating_add(bytes.len() as u64);
    }
}

impl Write for HashWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        for chunk in bytes.chunks(64 * 1024) {
            if self.cancellation.is_cancelled() {
                return Err(std::io::Error::other("logical context hashing cancelled"));
            }
            self.feed(chunk);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) struct LogicalContextHashMeasurement {
    owner: Weak<PreviousPrefix>,
    sequence: u64,
}

impl LogicalContextHash {
    pub(super) fn begin(&mut self) -> LogicalContextHashMeasurement {
        self.next_sequence = self.next_sequence.saturating_add(1);
        LogicalContextHashMeasurement {
            owner: Arc::downgrade(&self.previous),
            sequence: self.next_sequence,
        }
    }
}

impl LogicalContextHashMeasurement {
    pub(super) fn measure_and_publish(
        self,
        request: &ResponsesApiRequest,
        cancellation: &CancellationToken,
        timing: &TurnTimingState,
        identity: &super::ResponseAttemptIdentity,
    ) {
        let owner = self.owner.upgrade();
        let previous = owner.as_ref().and_then(|owner| {
            let previous = owner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            previous.as_ref().filter(|(sequence, _)| *sequence < self.sequence)
                .map(|(_, prefix)| Arc::clone(prefix))
        });
        let started = tracing::enabled!(target: "codex.prompt_measurement", tracing::Level::DEBUG)
            .then(Instant::now);
        let Ok((hash, bytes, reused_bytes, prefix)) =
            Self::measure(previous.as_deref(), request, cancellation)
        else {
            return;
        };
        if cancellation.is_cancelled() {
            return;
        }
        if let Some(started) = started {
            tracing::debug!(target: "codex.prompt_measurement",
                measurement_phase = "logical_context_hash",
                elapsed_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                serialized_bytes = bytes,
                reused_prefix_bytes = reused_bytes,
                logical_sha256 = hash.as_str(),
                "logical prompt measurement");
        }
        timing.record_model_context_sha256_for_request(
            &identity.sampling_request_id,
            &identity.physical_attempt_id,
            hash,
        );
        if let Some(owner) = owner {
            let old_prefix = {
                let mut current = owner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if current.as_ref().is_none_or(|(sequence, _)| *sequence < self.sequence) {
                    current.replace((self.sequence, Arc::new(prefix)))
                } else {
                    None
                }
            };
            drop(old_prefix);
        }
    }

    fn measure(
        previous: Option<&Prefix>,
        request: &ResponsesApiRequest,
        cancellation: &CancellationToken,
    ) -> serde_json::Result<(String, u64, u64, Prefix)> {
        let previous = previous.filter(|previous| {
            previous.input.len() <= request.input.len()
                && previous
                    .input
                    .iter()
                    .zip(request.input.iter())
                    .all(|(before, after)| !cancellation.is_cancelled() && same_serialized_item(before, after))
        });
        // Policy and tool schemas are sent as part of input. Checkpoint inside
        // that array without materializing a contiguous copy, and always hash
        // the current text controls after closing the array.
        let (mut writer, skip) = match previous {
            Some(previous) => (previous.writer.clone(), previous.input.len()),
            None => {
                let mut writer = HashWriter { cancellation: cancellation.clone(), ..HashWriter::default() };
                writer.feed(LOGICAL_PROMPT_HEAD);
                writer.feed(b"[");
                (writer, 0)
            }
        };
        writer.cancellation = cancellation.clone();
        let reused_bytes = previous.map_or(0, |previous| previous.writer.bytes);
        for (index, item) in request.input.iter().enumerate().skip(skip) {
            if index != 0 {
                writer.feed(b",");
            }
            serde_json::to_writer(&mut writer, &codex_protocol::models::ProviderItem(item))?;
        }
        let mut complete = writer.clone();
        complete.feed(b"]");
        complete.feed(LOGICAL_PROMPT_SEPARATOR);
        serde_json::to_writer(&mut complete, &request.text)?;
        complete.feed(LOGICAL_PROMPT_TAIL);
        let hash = hex::encode(complete.hash.finalize());

        let prefix = Prefix {
            input: request.input.clone(),
            writer,
        };
        Ok((hash, complete.bytes, reused_bytes, prefix))
    }
}

pub(super) fn same_serialized_item(before: &ResponseItem, after: &ResponseItem) -> bool {
    if std::ptr::eq(before, after) {
        return true;
    }
    match (before, after) {
        // Responses Lite carries an ordered JSON tool catalog in input.
        (
            ResponseItem::AdditionalTools {
                id: before_id,
                role: before_role,
                tools: before_tools,
            },
            ResponseItem::AdditionalTools {
                id: after_id,
                role: after_role,
                tools: after_tools,
            },
        ) => {
            before_id == after_id
                && before_role == after_role
                && (Arc::ptr_eq(before_tools, after_tools)
                    || (before_tools.len() == after_tools.len()
                        && before_tools.iter().zip(after_tools.iter()).all(|(before, after)| {
                            super::ordered_json_values_match(before, after)
                        })))
        }
        // These variants contain only ordered/typed fields. In particular,
        // function arguments are exact strings, not parsed JSON objects.
        (
            ResponseItem::Message { .. }
            | ResponseItem::AgentMessage { .. }
            | ResponseItem::Reasoning { .. }
            | ResponseItem::FunctionCall { .. }
            | ResponseItem::FunctionCallOutput { .. }
            | ResponseItem::CustomToolCall { .. }
            | ResponseItem::CustomToolCallOutput { .. }
            | ResponseItem::ConfigurationUpdate { .. }
            | ResponseItem::Compaction { .. },
            _,
        ) => before == after,
        // Do not infer byte equality for unknown representations, unordered
        // maps (shell environments), or arbitrary JSON in other tool items.
        _ => false,
    }
}
