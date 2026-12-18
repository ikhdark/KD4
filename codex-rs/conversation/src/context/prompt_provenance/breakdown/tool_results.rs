use super::hex_hash;
use super::PromptContextBreakdown;
use super::ToolOrigins;
use super::super::measurement::checkpointed_hash_update;
use super::super::measurement::CheckpointWriter;
use super::super::measurement::content_aware_serialized_tokens_with_checkpoint;
use super::super::PromptContextCategory;
use super::super::PromptProvenanceSidecar;
use super::super::RetainedToolResultTokens;
use codex_otel::ModelToolResultTelemetry;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseItem;
use codex_utils_output_truncation::model_token_count;
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashMap;

impl PromptContextBreakdown {
    pub(super) fn record_tool_result(
        &mut self,
        (input_index, item): (usize, &ResponseItem),
        serialized: &[u8],
        origins: &ToolOrigins<'_>,
        retained_tokens: Option<&RetainedToolResultTokenLookup<'_>>,
        embedded_base: bool,
        checkpoint: &impl Fn() -> serde_json::Result<()>,
    ) -> serde_json::Result<bool> {
        let (kind, call_id, output) = match item {
            ResponseItem::FunctionCallOutput { call_id, output, .. } =>
                ("function_call_output", call_id, output),
            ResponseItem::CustomToolCallOutput { call_id, output, .. } =>
                ("custom_tool_call_output", call_id, output),
            _ => return Ok(false),
        };
        let text_only = match &output.body {
            FunctionCallOutputBody::Text(_) => true,
            FunctionCallOutputBody::ContentItems(items) => {
                let mut text_only = true;
                for item in items {
                    checkpoint()?;
                    if !matches!(item, FunctionCallOutputContentItem::InputText { .. }) {
                        text_only = false;
                        break;
                    }
                }
                text_only
            }
        };
        // Hashes identify the actual projected representation, not its original
        // artifact. Retries and later history inclusions each retain a record.
        let started = tracing::enabled!(target: "codex.prompt_measurement", tracing::Level::DEBUG)
            .then(std::time::Instant::now);
        let mut hasher = Sha256::new();
        checkpointed_hash_update(&mut hasher, serialized, checkpoint)?;
        let representation_hash = hasher.finalize().into();
        let hash_elapsed_ns = started.map(|started| started.elapsed().as_nanos());
        let attribution = ModelToolResultTelemetry {
            input_index,
            kind,
            tool_name: origins.get(call_id.as_str()).copied().flatten()
                .map(|(name, _)| name.to_owned()),
            tool_namespace: origins.get(call_id.as_str()).copied().flatten()
                .and_then(|(_, namespace)| namespace.map(str::to_owned)),
            call_id_sha256: hex_hash(&Sha256::digest(call_id.as_bytes()).into()),
            representation_sha256: hex_hash(&representation_hash),
            serialized_bytes: u64::try_from(serialized.len()).unwrap_or(u64::MAX),
            estimated_tokens: content_aware_serialized_tokens_with_checkpoint(serialized, checkpoint)?,
            // Exact telemetry is optional; the synchronous tokenizer has no
            // checkpoints, so bound each new count and retain the coarse estimate.
            tokenizer_estimate: if text_only && serialized.len() <= MAX_TOOL_TOKENIZER_BYTES {
                checkpoint()?;
                let retained = match retained_tokens {
                    Some(lookup) => lookup.count(item, serialized, checkpoint)?,
                    None => None,
                };
                let tokens = retained.unwrap_or_else(|| cached_tool_result_tokens(serialized, representation_hash));
                checkpoint()?;
                Some(tokens)
            } else {
                None
            },
        };
        if let Some(started) = started {
            tracing::debug!(target: "codex.prompt_measurement",
                measurement_phase = "tool_result_attribution", input_index,
                serialized_bytes = attribution.serialized_bytes,
                representation_sha256 = attribution.representation_sha256.as_str(),
                hash_elapsed_ns = u64::try_from(hash_elapsed_ns.unwrap_or_default()).unwrap_or(u64::MAX),
                elapsed_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                "logical prompt measurement");
        }
        self.record(
            if embedded_base {
                PromptContextCategory::BaseSystem
            } else {
                PromptContextCategory::ToolOutputs
            },
            attribution.serialized_bytes,
            attribution.estimated_tokens,
            serialized,
            checkpoint,
        )?;
        self.tool_result_attribution.push(attribution);
        Ok(true)
    }
}

const MAX_TOOL_TOKENIZER_BYTES: usize = 128 * 1024;

pub(super) struct RetainedToolResultTokenLookup<'a> {
    source: &'a RetainedToolResultTokens,
    positions: [HashMap<String, Option<usize>>; 2],
}

impl<'a> RetainedToolResultTokenLookup<'a> {
    pub(super) fn new(
        sidecar: &'a PromptProvenanceSidecar,
        checkpoint: &impl Fn() -> serde_json::Result<()>,
    ) -> serde_json::Result<Option<Self>> {
        let Some(source) = &sidecar.tool_result_token_source else { return Ok(None) };
        let Some(items) = source.items.upgrade() else { return Ok(None) };
        let mut positions: [HashMap<String, Option<usize>>; 2] = Default::default();
        // Retain only lookup keys during diagnostics, not the raw history Arc.
        // An ambiguous legacy ID takes the representation-checked fallback.
        for (index, item) in items.iter().enumerate() {
            checkpoint()?;
            if let Some((kind, false, call_id)) = crate::tool_occurrence::identity(item)
                && let Some(positions) = positions.get_mut(usize::from(kind))
            {
                positions.entry(call_id.to_owned())
                    .and_modify(|position| *position = None)
                    .or_insert(Some(index));
            }
        }
        Ok(Some(Self { source, positions }))
    }

    fn count(
        &self,
        item: &ResponseItem,
        serialized: &[u8],
        checkpoint: &impl Fn() -> serde_json::Result<()>,
    ) -> serde_json::Result<Option<u64>> {
        let Some((kind, false, id)) = crate::tool_occurrence::identity(item) else {
            return Ok(None);
        };
        let Some(index) = self.positions[usize::from(kind)].get(id).copied().flatten() else {
            return Ok(None);
        };

        // Neither the logical item nor the wire bytes imply the exact retained
        // representation: projections can substitute receipts or encode a
        // different envelope. Compare the actual bytes without copying them.
        {
            let Some(items) = self.source.items.upgrade() else { return Ok(None) };
            let mut writer = CheckpointWriter::new(ExactBytes(serialized), checkpoint);
            let matched = serde_json::to_writer(&mut writer, &items[index]);
            match matched {
                Ok(()) if writer.inner.0.is_empty() => {}
                Ok(()) => return Ok(None),
                Err(error) if error.io_error_kind() == Some(std::io::ErrorKind::InvalidData) => {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            }
        }
        if let Some(count) = self.source.counts.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).get(&index).copied()
        {
            return Ok(Some(count));
        }
        checkpoint()?;
        let count = tool_result_tokens(serialized);
        checkpoint()?;
        self.source.counts.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).insert(index, count);
        Ok(Some(count))
    }
}

struct ExactBytes<'a>(&'a [u8]);

impl std::io::Write for ExactBytes<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let Some(rest) = self.0.strip_prefix(bytes) else {
            return Err(std::io::ErrorKind::InvalidData.into());
        };
        self.0 = rest;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn tool_result_tokens(serialized: &[u8]) -> u64 {
    u64::try_from(model_token_count(std::str::from_utf8(serialized).unwrap_or_default()))
        .unwrap_or(u64::MAX)
}

/// Keep a bounded exact-byte fallback for standalone or reprojected requests
/// that do not match a retained history output. Never tokenize while locked.
fn cached_tool_result_tokens(serialized: &[u8], hash: [u8; 32]) -> u64 {
    const MAX_BYTES: usize = 4 * 1024 * 1024;
    const MAX_ENTRY_BYTES: usize = MAX_TOOL_TOKENIZER_BYTES;
    const MAX_ENTRIES: usize = 512;
    type Entry = ([u8; 32], Box<[u8]>, u64);
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::VecDeque<Entry>>> =
        std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if serialized.len() <= MAX_ENTRY_BYTES {
        let entries = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, _, tokens)) = entries.iter()
            .find(|(key, bytes, _)| *key == hash && bytes.as_ref() == serialized)
        {
            return *tokens;
        }
    }
    let tokens = tool_result_tokens(serialized);
    if serialized.len() <= MAX_ENTRY_BYTES {
        let mut entries = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // Another request may have finished the same count while this one ran.
        if !entries.iter().any(|(key, bytes, _)| *key == hash && bytes.as_ref() == serialized) {
            let mut bytes: usize = entries.iter().map(|(_, bytes, _)| bytes.len()).sum();
            while entries.len() >= MAX_ENTRIES || bytes + serialized.len() > MAX_BYTES {
                if let Some((_, removed, _)) = entries.pop_front() { bytes -= removed.len(); }
            }
            entries.push_back((hash, serialized.into(), tokens));
        }
    }
    tokens
}
