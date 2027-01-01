//! Selection from bytes the producer still holds: metadata, line-index reuse, the selection cache and the model ceiling.

mod script;

use std::sync::Arc;
use std::sync::OnceLock;

use codex_protocol::artifact::script_pages;
use codex_tools::CanonicalByteRange;
use codex_tools::CanonicalToolResult;
use codex_tools::CanonicalToolResultKind;

use super::LOGICAL_ARTIFACT_METADATA_VERSION;
use super::LogicalArtifactMetadata;
use super::RECOVERY_AGGREGATE_TOKEN_CEILING;
use super::ReadToolOutputError;
use super::ReadToolOutputResult;
use super::ToolOutputSelector;
use super::canonical_line_starts;
use super::largest_fitting_byte_prefix;
use super::response_fits_recovery_token_ceiling;
use super::select_tool_output_snapshot;
use super::successful_byte_selector_result;
use crate::exact_reuse::ExactResultCache;
use crate::exact_reuse::ExactReuseKey;
pub use script::select_file_snapshot_for_script;

type FileLineIndexKey = ExactReuseKey<(), (String, u64), &'static str, ()>;

static FILE_LINE_INDEXES: OnceLock<ExactResultCache<FileLineIndexKey, Vec<u64>>> =
    OnceLock::new();

fn producer_line_starts(canonical: &CanonicalToolResult) -> Vec<u64> {
    // Reuse LF coordinates across different queries on these same bytes. An
    // absent index for newline-dense input is not a cached success.
    if canonical.kind != CanonicalToolResultKind::Text
        || !canonical.complete
        || canonical.bytes.len() < 16 * 1024
    {
        return canonical_line_starts(&canonical.bytes).unwrap_or_default();
    }
    let key = ExactReuseKey {
        operation: "source.line_starts",
        inputs: (),
        source_revision: (canonical.sha256.clone(), canonical.exact_bytes),
        backend: "canonical_utf8",
        configuration: (),
    };
    let cache = FILE_LINE_INDEXES.get_or_init(|| ExactResultCache::new(32, 1024 * 1024));
    if let Some(starts) = cache.get(&key) {
        return (*starts).clone();
    }
    let Ok(starts) = canonical_line_starts(&canonical.bytes) else {
        return Vec::new();
    };
    let charge = starts.capacity() * std::mem::size_of::<u64>() + 256;
    if charge <= 128 * 1024 {
        cache.insert(key, Arc::new(starts.clone()), charge);
    }
    starts
}

fn producer_snapshot_metadata(
    canonical: &CanonicalToolResult,
    artifact_id: String,
    selectors: &[ToolOutputSelector],
) -> LogicalArtifactMetadata {
    LogicalArtifactMetadata {
        version: LOGICAL_ARTIFACT_METADATA_VERSION,
        artifact_id,
        canonical_kind: canonical.kind,
        canonical_sha256: canonical.sha256.clone(),
        retained_sha256: None,
        canonical_bytes: canonical.exact_bytes,
        retained_bytes: canonical.exact_bytes,
        capture_complete: canonical.complete,
        complete: canonical.unavailable_ranges.is_empty(),
        unavailable_ranges: canonical.unavailable_ranges.clone(),
        json_pointers: canonical.json_pointers.clone(),
        sections: canonical.sections.clone(),
        // An absent dense table uses batch-local checkpoints on demand.
        line_starts: if selectors.iter().any(|selector| matches!(selector,
            ToolOutputSelector::Lines { .. } | ToolOutputSelector::Search { .. }
            | ToolOutputSelector::Structured { .. }
        )) {
            producer_line_starts(canonical)
        } else {
            Vec::new()
        },
        segments: Vec::new(),
    }
}

/// Select exact excerpts from the canonical bytes the producer still owns.
/// The caller must have persisted this same identity before exposing its handle.
pub fn select_producer_snapshot(
    canonical: &CanonicalToolResult,
    artifact_id: &str,
    selectors: Vec<ToolOutputSelector>,
    token_ceiling: usize,
) -> Result<ReadToolOutputResult, ReadToolOutputError> {
    select_tool_output_snapshot(
        &producer_snapshot_metadata(canonical, artifact_id.to_owned(), &selectors),
        &canonical.bytes,
        selectors,
        token_ceiling,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileSelectionBudget {
    Script,
    Model(usize),
}

type FileSelectionKey =
    ExactReuseKey<Option<Vec<ToolOutputSelector>>, (String, u64), &'static str, FileSelectionBudget>;

type PreparedFileSelection = (ReadToolOutputResult, Option<ToolOutputSelector>);

static FILE_SELECTIONS: OnceLock<ExactResultCache<FileSelectionKey, PreparedFileSelection>> =
    OnceLock::new();

/// Native read_file already opened and hashed the current authorized bytes.
/// Only byte-derived preparation is reused; the caller remains responsible for
/// paths, receipts, inspection, recovery artifacts and the current delivery.
pub fn select_current_file_snapshot(
    canonical: &CanonicalToolResult,
    selectors: Option<Vec<ToolOutputSelector>>,
    script: bool,
    token_ceiling: usize,
) -> Result<(ReadToolOutputResult, Option<ToolOutputSelector>), ReadToolOutputError> {
    let budget = if script {
        FileSelectionBudget::Script
    } else {
        FileSelectionBudget::Model(
            token_ceiling.min(RECOVERY_AGGREGATE_TOKEN_CEILING.saturating_sub(1_000)),
        )
    };
    // Cache only queries resolved from the current canonical bytes. JSON
    // pointers here are lexical addresses validated by the selector owner.
    // Structural indexes and other dependencies are not covered by this key.
    let key = (canonical.kind == CanonicalToolResultKind::Text
        && canonical.complete
        && canonical.unavailable_ranges.is_empty()
        && canonical.sections.is_empty()
        && canonical.bytes.len() >= 1024
        && selectors.as_ref().is_none_or(|selectors| {
            selectors.iter().all(|selector| matches!(selector,
                ToolOutputSelector::Lines { .. }
                | ToolOutputSelector::Bytes { .. }
                | ToolOutputSelector::Tail { .. }
                | ToolOutputSelector::JsonPointer { .. }
                | ToolOutputSelector::Search { regex: false, enclosing: false, .. }))
        }))
        .then(|| ExactReuseKey {
            operation: "read_file.selection",
            inputs: selectors.clone(),
            source_revision: (canonical.sha256.clone(), canonical.exact_bytes),
            backend: "current_file_text",
            configuration: budget,
        });
    let cache = FILE_SELECTIONS.get_or_init(|| ExactResultCache::new(32, 2 * 1024 * 1024));
    if let Some(result) = key.as_ref().and_then(|key| cache.get(key)) {
        return Ok((*result).clone());
    }
    let ((result, continuation), encoded) = match budget {
        FileSelectionBudget::Script => {
            let (selection, bytes) = script::select_with_size(canonical, selectors)?;
            (selection, Some(bytes))
        }
        FileSelectionBudget::Model(tokens) => (
            select_file_snapshot_with_ceiling(canonical, selectors, tokens)?,
            None,
        ),
    };
    // A normal default preview can have an exact continuation. It carries
    // no artifact ID; the caller binds recovery to this new observation.
    // Never cache an incomplete explicit selection or search cursor.
    if let Some(key) = key
        && (continuation.is_none()
            || (key.inputs.is_none()
                && matches!(continuation, Some(ToolOutputSelector::Bytes { .. }))))
        && result.selection_outcome() == crate::SelectionStatus::Complete
        && result.results.iter().all(|row| {
            !row.selector.is_search()
                || row.value.as_ref().is_some_and(|value| {
                    value["coverage_complete"] == true && value["search_exhausted"] == true
                })
        })
        && result.results.iter().all(|row| row.exact_bytes.unwrap_or(0) <= 256 * 1024)
        && let Some(encoded) = encoded.or_else(|| script_pages::serialized_len(&result).ok())
        && let Ok(inputs) = script_pages::serialized_len(&key.inputs)
        && encoded.saturating_add(inputs) <= 256 * 1024
    {
        let charge = encoded + inputs + 1024;
        cache.insert(key, Arc::new((result.clone(), continuation.clone())), charge);
    }
    Ok((result, continuation))
}

pub fn select_file_snapshot_with_ceiling(
    canonical: &CanonicalToolResult,
    selectors: Option<Vec<ToolOutputSelector>>,
    token_ceiling: usize,
) -> Result<(ReadToolOutputResult, Option<ToolOutputSelector>), ReadToolOutputError> {
    let token_ceiling = token_ceiling.min(RECOVERY_AGGREGATE_TOKEN_CEILING.saturating_sub(1_000));
    let artifact_id = uuid::Uuid::nil().to_string();
    if let Some(selectors) = selectors {
        let metadata = producer_snapshot_metadata(canonical, artifact_id, &selectors);
        return select_tool_output_snapshot(&metadata, &canonical.bytes, selectors, token_ceiling)
            .map(|result| (result, None));
    }
    // Leave room for the file-specific path, coverage, and continuation fields,
    // and the enclosing code-mode result, outside the shared recovery envelope.
    let page_bytes = largest_fitting_byte_prefix(
        &artifact_id,
        canonical.exact_bytes,
        CanonicalByteRange::new(0, canonical.exact_bytes),
        &canonical.bytes,
        token_ceiling,
    );
    let budget_error = || ReadToolOutputError::InvalidRange(
        "response budget is too small for the first source fragment".into(),
    );
    if page_bytes == 0 && canonical.exact_bytes != 0 {
        return Err(budget_error());
    }
    let range = CanonicalByteRange::new(0, page_bytes);
    let continuation = (page_bytes < canonical.exact_bytes).then_some(ToolOutputSelector::Bytes {
        start: page_bytes,
        end: canonical.exact_bytes,
    });
    let response = ReadToolOutputResult {
        artifact_id,
        canonical_sha256: canonical.sha256.clone(),
        canonical_bytes: canonical.exact_bytes,
        retained_bytes: canonical.exact_bytes,
        capture_complete: true,
        complete: true,
        unavailable_ranges: Vec::new(),
        results: vec![successful_byte_selector_result(
            range,
            &canonical.bytes[..page_bytes as usize],
        )],
    };
    if !response_fits_recovery_token_ceiling(&response, token_ceiling) {
        return Err(budget_error());
    }
    Ok((response, continuation))
}
