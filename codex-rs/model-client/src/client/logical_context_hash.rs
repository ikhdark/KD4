use std::io::Write;
use std::sync::Arc;
use std::time::Instant;

use codex_api::ResponsesApiRequest;
use codex_api::ResponsesInput;
use codex_protocol::models::ResponseItem;
use codex_turn_timing::TurnTimingState;
use sha2::Digest;
use sha2::Sha256;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

/// Only the preceding logical request in this turn. This is measurement state,
/// not proof of a dispatch or authority to reuse a provider response ID.
#[derive(Default)]
pub(super) struct LogicalContextHash {
    previous: Option<Prefix>,
}

struct Prefix {
    instructions: Arc<str>,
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

pub(super) struct PendingLogicalContextHash {
    task: AbortOnDropHandle<(LogicalContextHash, Option<String>)>,
    _cancel_on_drop: tokio_util::sync::DropGuard,
}

impl LogicalContextHash {
    pub(super) fn start(&mut self, request: ResponsesApiRequest) -> PendingLogicalContextHash {
        let mut context = std::mem::take(self);
        let cancellation = CancellationToken::new();
        let cancel_on_drop = cancellation.clone().drop_guard();
        let span = tracing::Span::current();
        let task = AbortOnDropHandle::new(tokio::task::spawn_blocking(move || {
            let _span = span.enter();
            let started = tracing::enabled!(target: "codex.prompt_measurement", tracing::Level::DEBUG)
                .then(Instant::now);
            let hash = context.measure(&request, cancellation).ok().map(|(hash, bytes, reused_bytes)| {
                if let Some(started) = started {
                    tracing::debug!(target: "codex.prompt_measurement",
                        measurement_phase = "logical_context_hash",
                        elapsed_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                        serialized_bytes = bytes,
                        reused_prefix_bytes = reused_bytes,
                        logical_sha256 = hash.as_str(),
                        "logical prompt measurement");
                }
                hash
            });
            (context, hash)
        }));
        PendingLogicalContextHash { task, _cancel_on_drop: cancel_on_drop }
    }

    pub(super) async fn collect(
        &mut self,
        mut pending: PendingLogicalContextHash,
        timing: &TurnTimingState,
    ) {
        if let Ok((context, hash)) = (&mut pending.task).await {
            *self = context;
            if let Some(hash) = hash {
                timing.record_model_context_sha256(hash);
            }
        }
    }

    fn measure(
        &mut self,
        request: &ResponsesApiRequest,
        cancellation: CancellationToken,
    ) -> serde_json::Result<(String, u64, u64)> {
        let previous = self.previous.as_ref().filter(|previous| {
            (Arc::ptr_eq(&previous.instructions, &request.instructions)
                || previous.instructions == request.instructions)
                && previous.input.len() <= request.input.len()
                && previous
                    .input
                    .iter()
                    .zip(request.input.iter())
                    .all(|(before, after)| !cancellation.is_cancelled() && same_serialized_item(before, after))
        });
        // Hash the compact JSON of (instructions, input, tools, text controls),
        // checkpointed inside the inner array. Drain neither input segment
        // into a contiguous copy. Do not reuse the old closing bytes or tools.
        let (mut writer, skip) = match previous {
            Some(previous) => (previous.writer.clone(), previous.input.len()),
            None => {
                let mut writer = HashWriter { cancellation: cancellation.clone(), ..HashWriter::default() };
                writer.feed(b"[");
                serde_json::to_writer(&mut writer, &request.instructions)?;
                writer.feed(b",[");
                (writer, 0)
            }
        };
        writer.cancellation = cancellation;
        let reused_bytes = previous.map_or(0, |previous| previous.writer.bytes);
        for (index, item) in request.input.iter().enumerate().skip(skip) {
            if index != 0 {
                writer.feed(b",");
            }
            serde_json::to_writer(&mut writer, item)?;
        }
        let mut complete = writer.clone();
        complete.feed(b"],");
        serde_json::to_writer(&mut complete, &request.tools)?;
        complete.feed(b",");
        serde_json::to_writer(&mut complete, &request.text)?;
        complete.feed(b"]");
        let hash = hex::encode(complete.hash.finalize());

        if let Some(previous) = &mut self.previous {
            previous.instructions = Arc::clone(&request.instructions);
            previous.input = request.input.clone();
            previous.writer = writer;
        } else {
            self.previous = Some(Prefix {
                instructions: Arc::clone(&request.instructions),
                input: request.input.clone(),
                writer,
            });
        }
        Ok((hash, complete.bytes, reused_bytes))
    }
}

fn same_serialized_item(before: &ResponseItem, after: &ResponseItem) -> bool {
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
            | ResponseItem::Compaction { .. }
            | ResponseItem::ContextCompaction { .. },
            _,
        ) => before == after,
        // Do not infer byte equality for unknown representations, unordered
        // maps (shell environments), or arbitrary JSON in other tool items.
        _ => false,
    }
}
