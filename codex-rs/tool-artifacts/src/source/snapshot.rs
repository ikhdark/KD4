//! Canonical source snapshot assembly and recovery recipes.
use codex_protocol::artifact::script_pages::serialized_len;
use crate::exact_reuse::ExactResultCache;
use crate::{
    ReadToolOutputResult, ReadToolOutputError, ToolOutputSelector, ToolOutputSelectorResult,
    ToolOutputSelectorStatus as Status, raw_json_pointer_index,
};
use codex_protocol::artifact::script_pages::PAGE_BYTES;
use codex_tools::{CanonicalJsonIndex, CanonicalJsonPointer, CanonicalToolResult};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

static FILE_POINTERS: OnceLock<ExactResultCache<String, CanonicalJsonIndex>> = OnceLock::new();

fn file_pointer_index(canonical: &CanonicalToolResult) -> CanonicalJsonIndex {
    if canonical.bytes.len() > crate::json_pointers::MAX_FULL_JSON_INDEX_BYTES {
        return CanonicalJsonIndex::default();
    }
    let cache = FILE_POINTERS.get_or_init(|| ExactResultCache::new(16, 512 * 1024));
    if let Some(index) = cache.get(&canonical.sha256) {
        return (*index).clone();
    }
    let Some(index) = raw_json_pointer_index(&canonical.bytes) else {
        return CanonicalJsonIndex::default();
    };
    use std::mem::size_of;
    // A child address has its own allocation even when the same address
    // already exists as a map key. Include both directories and map storage.
    let charge = index.iter().map(|(key, entry)| {
        const MAP_SLOT: usize = 2 * size_of::<(String, CanonicalJsonPointer)>() + 32;
        key.capacity()
            .saturating_add(MAP_SLOT)
            .saturating_add(entry.direct_children.capacity().saturating_mul(size_of::<String>()))
            .saturating_add(entry.direct_children.iter().map(String::capacity).sum::<usize>())
    }).sum::<usize>().saturating_add(256);
    let index = CanonicalJsonIndex::from_wire_map(index);
    if charge <= 128 * 1024 {
        cache.insert(canonical.sha256.clone(), Arc::new(index.clone()), charge);
    }
    index
}

const RECOVERY_RECIPE_MAX_BYTES: usize = 16 * 1024;

pub fn file_snapshot(
    contents: String,
    selectors: Option<&[ToolOutputSelector]>,
) -> Result<CanonicalToolResult, ReadToolOutputError> {
    let mut canonical = CanonicalToolResult::text(contents);
    if selectors
        .into_iter()
        .flatten()
        .any(|selector| matches!(selector, ToolOutputSelector::JsonPointer { .. }))
    {
        // Index failure belongs to JSON selectors, not the raw snapshot or its
        // independent line/byte/search siblings. The selector owner reports it.
        canonical.json_pointers = file_pointer_index(&canonical);
    }
    Ok(canonical)
}

pub fn file_recovery_recipe(
    output: &serde_json::Value,
    artifact_id: &str,
    max_selectors: usize,
) -> Option<serde_json::Value> {
    // Include the escaped envelope, byte count fields, array separators and
    // both copies of the accepted selectors in the bound. The core adapter may
    // add the reserved max_bytes value after constructing the recipe.
    let mut recipe = json!({
        "tool":"read_tool_output",
        "snapshot": {
            "artifact_id":artifact_id,
            "canonical_sha256":output.get("canonical_sha256").unwrap_or(&output["source_sha256"]),
            "canonical_bytes":output["canonical_bytes"],
        },
        "selection_complete":output["complete"] == true,
        "file_complete":output["file_complete"] == true,
        "retained_artifact_complete":output["retained_artifact_complete"] == true,
        "remaining_selectors":[],
        "omitted_selectors":usize::MAX,
        "remaining_selector_source":"read_file_result_v1",
        "arguments":{
            "artifact_id":artifact_id,
            "selectors":[],
            "max_bytes":PAGE_BYTES,
        },
    });

    let mut bytes = serialized_len(&recipe).ok()?;
    let mut seen = HashSet::new();
    let mut selectors = Vec::new();
    let mut omitted = 0;
    visit_recovery_selectors(output, |selector| {
        // Value equality ignores object key order; preserve that identity
        // even when preserve_order is enabled. Do not store the entire
        // undelivered plan in a second Vec beside its source receipt.
        let mut canonical = selector.clone();
        canonical.sort_all_objects();
        let key = canonical.to_string();
        let next = bytes
            .saturating_add(key.len().saturating_mul(2))
            .saturating_add(2 * usize::from(!selectors.is_empty()));
        if !seen.insert(key) {
            return;
        }
        if selectors.len() < max_selectors && next <= RECOVERY_RECIPE_MAX_BYTES {
            bytes = next;
            selectors.push(selector.clone());
        } else {
            omitted += 1;
        }
    });
    if seen.is_empty() {
        return None;
    }

    let fields = recipe.as_object_mut()?;
    if omitted == 0 {
        fields.remove("omitted_selectors");
        fields.remove("remaining_selector_source");
    } else {
        fields.insert("omitted_selectors".into(), json!(omitted));
    }
    if selectors.is_empty() {
        // No executable inline batch. Calling read_tool_output with no
        // selectors would instead read an unrelated default prefix.
        fields.remove("arguments");
    } else {
        let arguments = fields.get_mut("arguments").and_then(Value::as_object_mut)?;
        arguments.remove("max_bytes");
        arguments.insert("selectors".into(), json!(&selectors));
        fields.insert("remaining_selectors".into(), json!(selectors));
    }
    Some(recipe)
}

/// Full selector order for `recovery.remaining_selector_source:read_file_result_v1`.
/// The bounded inline selectors are a subset, not a cursor: omit selectors
/// already admitted when batching the remaining unique entries against the
/// same snapshot. Everything needed is in the original read_file receipt.
fn visit_recovery_selectors(output: &Value, mut visit: impl FnMut(&Value)) {
    if let Some(continuation) = output.get("continuation").filter(|value| !value.is_null()) {
        visit(continuation);
    }
    for result in output["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|result| result["complete"] == false)
    {
        let children = result["child_selectors"].as_array();
        let status = ToolOutputSelectorResult::row_status(result);
        let is_search = result["selector"]["kind"] == "search" && status == Some(Status::Ok);
        let missing = result["value"]["missing_context"].as_array();
        if is_search {
            missing.into_iter().flatten().for_each(&mut visit);
        }
        // With no hydration the search owner maps each normalized child
        // to its exact byte extent (or the child itself). Do not also
        // request those lines. Keep the fallback for absent/partial maps.
        let missing_context = is_search
            && result["value"]["hydrated_ranges"].as_array().is_some_and(Vec::is_empty)
            && children.is_some_and(|children| missing.is_none_or(|map| map.len() != children.len()));
        if missing_context || status != Some(Status::Ok) {
            // Exact overflow children can include navigation outside the
            // selection (notably a tail's earlier prefix). A recovery recipe
            // must carry the original extent, not unrelated directory entries.
            if matches!(status, Some(Status::SelectorTooLarge | Status::AggregateOmitted))
                && let (Some(mut start), Some(end)) = (
                    result["canonical_range"]["start"].as_u64(),
                    result["canonical_range"]["end"].as_u64(),
                )
            {
                // Keep the fitted first fragment and cover its exact suffix.
                if let Some(first) = children.and_then(|children| children.first())
                    && first["kind"] == "bytes"
                    && first["start"].as_u64() == Some(start)
                    && let Some(next) = first["end"].as_u64()
                    && start < next && next < end
                {
                    visit(first);
                    start = next;
                }
                visit(&json!({"kind":"bytes", "start":start, "end":end}));
                continue;
            }
            children.into_iter().flatten().for_each(&mut visit);
        }
        if let Some(continuation) = result.get("continuation").filter(|value| !value.is_null()) {
            if is_search {
                // Recover only the undelivered portion of the requested page,
                // not another full page beyond the caller's max_results.
                let requested = result["selector"]["max_results"]
                    .as_u64()
                    .unwrap_or(crate::ARTIFACT_SEARCH_DEFAULT_MAX_RESULTS as u64)
                    .min(crate::ARTIFACT_SEARCH_MAX_RESULTS as u64)
                    .min(result["value"]["total_matches"].as_u64().unwrap_or(0));
                let remaining = requested
                    .saturating_sub(result["value"]["matches_returned"].as_u64().unwrap_or(0));
                if remaining > 0 {
                    let mut continuation = continuation.clone();
                    continuation["max_results"] = json!(remaining);
                    visit(&continuation);
                }
            } else if result["selector"]["kind"] == "search" || children.is_none_or(Vec::is_empty) {
                // Exact overflows with child ranges already describe their remainder.
                visit(continuation);
            }
        }
    }
}

/// Coverage belongs to delivered bytes, not requested ranges or retained storage.
/// Shared search references need not be counted: their original text is already
/// present in an earlier result of this same response.
pub fn file_selection_complete(result: &ReadToolOutputResult) -> bool {
    covers_file(result.delivered_ranges(), result.canonical_bytes)
}

/// Input is ordered by start; overlaps, gaps and empty selections are significant.
pub(super) fn covers_file(ranges: Vec<(u64, u64)>, size: u64) -> bool {
    // An explicit empty byte selection can cover an empty file; no matches or
    // an invalid selector cannot claim coverage merely because its size is zero.
    if !ranges.first().is_some_and(|&(start, _)| start == 0) {
        return false;
    }
    let mut covered = 0;
    for (start, end) in ranges {
        if start > covered {
            break;
        }
        covered = covered.max(end);
    }
    covered == size
}
