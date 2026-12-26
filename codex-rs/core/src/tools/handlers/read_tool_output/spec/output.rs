use codex_agent_task_store::CriterionEvidenceKind;
use codex_tool_artifacts::HistoricalAuthenticity;
use codex_tool_artifacts::SelectionStatus;
use codex_tool_artifacts::ToolOutputSelectorStatus;
use codex_tool_artifacts::recovery::ContinuationStopReason;
use codex_tools::JsonSchema;
use serde_json::Number;

use super::ITEM_LANGUAGES;
use super::SYNTAX_ERROR_HELP;

const READ_TOOL_OUTPUT_OUTPUT_SOURCE_THREAD_ID_DESCRIPTION: &str =
    "Explicit self or verified descendant artifact owner; retain this argument on subsequent selections/continuations.";
const READ_TOOL_OUTPUT_OUTPUT_CANONICAL_SHA256_DESCRIPTION: &str =
    "Canonical snapshot digest, or null when the raw command log reader cannot supply a digest. A raw command log remains historically unverified even when it has a digest.";
const READ_TOOL_OUTPUT_OUTPUT_HISTORICAL_AUTHENTICITY_DESCRIPTION: &str =
    "Whether retained bytes match a producer-time digest. Independent of complete delivery, full capture, or current workspace freshness. Missing legacy receipts are unverified.";
const READ_TOOL_OUTPUT_OUTPUT_SELECTION_STATUS_DESCRIPTION: &str =
    "Requested-page delivery, not transport success or whole-file coverage. Partial and failed batches retain all successful siblings.";
const READ_TOOL_OUTPUT_OUTPUT_RETAINED_ARTIFACT_COMPLETE_DESCRIPTION: &str =
    "All canonical snapshot bytes are retained (decoded UTF-8 for UTF-16 read_file sources). This does not imply original encoded bytes are retained or the requested selection was delivered.";
const READ_TOOL_OUTPUT_OUTPUT_DELIVERED_SELECTION_COMPLETE_DESCRIPTION: &str =
    "All requested selectors were delivered completely; legacy complete has the same meaning.";
const READ_TOOL_OUTPUT_OUTPUT_CRITERION_EVIDENCE_DESCRIPTION: &str =
    "Durable source_inspection evidence reference for the original active typed attempt's exact inspect:path obligation, after all exact native snapshot bytes were acquired and the authorized current file matched its hash. Also discoverable in agent_task/get's result.task.validation_calls (without attempt_id). Search hydration, listings and retained bytes alone are not acquisition; this is not semantic correctness or a continuing freshness guarantee.";
const READ_TOOL_OUTPUT_OUTPUT_INSPECTION_PROOF_ERROR_DESCRIPTION: &str =
    "The native selection remains usable, but source-inspection proof could not be published (for example, the source changed or persistence failed). Never interpret this as an acquisition receipt.";
const READ_TOOL_OUTPUT_OUTPUT_REMAINING_SELECTORS_DESCRIPTION: &str =
    "Exact unfinished selections across all original owners, excluding delivered fragments. When resumable is true, pass these as selectors to read_tool_output with the same artifact_id and source_thread_id if supplied; never rerun the producer. A search cursor for a new page is not automatically widened into this selection.";
const READ_TOOL_OUTPUT_OUTPUT_PAGE_SELECTORS_DESCRIPTION: &str =
    "First up to eight independent pages of the unconsumed selector. Fetch in parallel; selector still describes the full remainder.";
const READ_TOOL_OUTPUT_OUTPUT_VALUE_DESCRIPTION: &str =
    "Exact selected JSON value, search_result, tail metadata (lines_returned, first_line_partial, last_line_unterminated, requested_lines_complete, window_bytes), or a structured page: rows [{row,value}], errors [{row,message}], malformed_rows and rows_scanned counts, rows_exhausted, coverage_complete. Structured values are projections, not exact source-byte acquisition; continuation resumes the same selection at the next unconsumed input row. A full JSONL page can carry a continuation when an EOF probe cannot confirm exhaustion; reading that row may still fail on the continuation.";
const READ_TOOL_OUTPUT_OUTPUT_MATCH_COUNT_COMPLETE_DESCRIPTION: &str =
    "For regex and bounded literal pages, false means total_matches and remaining_match_count are lower bounds from bounded lookahead, not full-source counts. Literal searches count exactly by default; exact_match_count:false permits bounded counting. Independent of source coverage and page delivery.";
const READ_TOOL_OUTPUT_OUTPUT_COVERAGE_COMPLETE_DESCRIPTION: &str =
    "The original source is fully retained. False means zero matches cannot establish absence; counts describe only retained bytes from start_byte.";
const READ_TOOL_OUTPUT_OUTPUT_SEARCH_EXHAUSTED_DESCRIPTION: &str =
    "No matches remain after this page within retained source. Independent of requested-page complete and coverage_complete.";
const READ_TOOL_OUTPUT_OUTPUT_PAGE_SHORTENED_DESCRIPTION: &str =
    "The match page was shortened for delivery. Resume at the search continuation, not the original cursor.";
const READ_TOOL_OUTPUT_OUTPUT_MISSING_CONTEXT_DESCRIPTION: &str =
    "Undelivered context for returned match coordinates. Recover these ranges on the same snapshot; a search continuation advances past those matches.";
const READ_TOOL_OUTPUT_OUTPUT_ENCLOSING_COMPLETE_DESCRIPTION: &str =
    "When enclosing was requested, all enclosing sections for returned hits were resolved and hydrated. False never claims ordinary context is a complete item.";
const READ_TOOL_OUTPUT_OUTPUT_QUALIFIED_NAME_DESCRIPTION: &str =
    "Absent for enclosure-only items such as anonymous callbacks.";
const READ_TOOL_OUTPUT_OUTPUT_UTF16_SLICES_DESCRIPTION: &str =
    "Code Mode only. Optional when hits share context or UTF-8 and UTF-16 differ. Each match maps to [result_index, hydrated_range_index or null, start_utf16, end_utf16] on this response. Use results[i].value.hydrated_ranges[j].text.slice(start,end), or results[i].text when j is null. Byte offsets remain canonical.";
const READ_TOOL_OUTPUT_OUTPUT_SHARED_DESCRIPTION: &str =
    "The exact bytes are contained in a text or data_base64 canonical_range in an earlier result of this same response. Slice that evidence by byte offset; no further read is needed. Overlapping contexts may be split into byte selectors. This never refers to another response or to a shared reference without bytes.";

fn enclosing_item_description() -> String {
    format!(
        concat!(
            "With enclosing:true, the smallest {ITEM_LANGUAGES} item containing the hit; ",
            "parser-derived, not type resolution. ",
            "Absent for imports and hits outside any item.",
        ),
        ITEM_LANGUAGES = ITEM_LANGUAGES,
    )
}

pub(crate) fn read_tool_output_output_schema(mut selector_schema: JsonSchema) -> serde_json::Value {
    // Invalid selectors are echoed in error results, so output coordinates must
    // describe the parsed unsigned values without imposing input validity bounds.
    for variant in selector_schema.one_of.iter_mut().flatten() {
        for property in variant
            .properties
            .iter_mut()
            .flat_map(|properties| properties.values_mut())
        {
            if property.minimum.is_some() {
                property.minimum = Some(Number::from(0));
                property.maximum = None;
            }
        }
    }
    let mut schema = serde_json::json!({
        "type": "object",
        "properties": {
            "artifact_id": {"type": "string"},
            "source_thread_id": {"type": "string", "description": READ_TOOL_OUTPUT_OUTPUT_SOURCE_THREAD_ID_DESCRIPTION},
            "canonical_sha256": {"type": ["string", "null"], "description": READ_TOOL_OUTPUT_OUTPUT_CANONICAL_SHA256_DESCRIPTION},
            "historical_authenticity": {"type": "string", "enum": HistoricalAuthenticity::ALL, "description": READ_TOOL_OUTPUT_OUTPUT_HISTORICAL_AUTHENTICITY_DESCRIPTION},
            "canonical_bytes": {"type": "integer", "minimum": 0},
            "retained_bytes": {"type": "integer", "minimum": 0},
            "complete": {"type": "boolean"},
            "selection_status": {"type": "string", "enum": SelectionStatus::ALL, "description": READ_TOOL_OUTPUT_OUTPUT_SELECTION_STATUS_DESCRIPTION},
            "retained_artifact_complete": {"type": "boolean", "description": READ_TOOL_OUTPUT_OUTPUT_RETAINED_ARTIFACT_COMPLETE_DESCRIPTION},
            "delivered_selection_complete": {"type": "boolean", "description": READ_TOOL_OUTPUT_OUTPUT_DELIVERED_SELECTION_COMPLETE_DESCRIPTION},
            "criterion_evidence": {
                "type": "object",
                "description": READ_TOOL_OUTPUT_OUTPUT_CRITERION_EVIDENCE_DESCRIPTION,
                "properties": {
                    "call_id": {"type": "string"}, "workspace_id": {"type": "string"},
                    "evidence_epoch": {"type": "integer", "minimum": 0},
                    "kind": {"const": CriterionEvidenceKind::SourceInspection}
                },
                "required": ["call_id", "workspace_id", "evidence_epoch", "kind"],
                "additionalProperties": false
            },
            "inspection_proof_error": {"type": "string", "description": READ_TOOL_OUTPUT_OUTPUT_INSPECTION_PROOF_ERROR_DESCRIPTION},
            "unavailable_ranges": {"type": "array", "items": {"$ref": "#/$defs/range"}},
            "results": {"type": "array", "items": {"$ref": "#/$defs/result"}},
            "continuation_stop": {
                "type": "object",
                "properties": {
                    "version": {"type": "integer", "enum": [1]},
                    "reason": {"type": "string", "enum": ContinuationStopReason::ALL},
                    "selector": {"anyOf": [{"$ref": "#/$defs/selector"}, {"type": "null"}]},
                    "resumable": {"type": "boolean"},
                    "remaining_selectors": {"type": "array", "items": {"$ref": "#/$defs/selector"}, "description": READ_TOOL_OUTPUT_OUTPUT_REMAINING_SELECTORS_DESCRIPTION},
                    "message": {"type": "string"},
                    "page_selectors": {"type": "array", "maxItems": 8, "items": {"$ref": "#/$defs/selector"}, "description": READ_TOOL_OUTPUT_OUTPUT_PAGE_SELECTORS_DESCRIPTION}
                },
                "required": ["version", "reason", "selector", "resumable", "remaining_selectors"],
                "additionalProperties": false
            }
        },
        "required": ["artifact_id", "canonical_sha256", "canonical_bytes", "retained_bytes", "complete", "retained_artifact_complete", "delivered_selection_complete", "results"],
        "additionalProperties": false,
        "$defs": {
            "selector": selector_schema,
            "range": {
                "type": "object",
                "properties": {"start": {"type": "integer", "minimum": 0}, "end": {"type": "integer", "minimum": 0}},
                "required": ["start", "end"],
                "additionalProperties": false
            },
            "result": {
                "type": "object",
                "properties": {
                    "selector": {"$ref": "#/$defs/selector"},
                    "status": {"type": "string", "enum": ToolOutputSelectorStatus::ALL},
                    "complete": {"type": "boolean"},
                    "exact_bytes": {"type": "integer", "minimum": 0},
                    "canonical_range": {"$ref": "#/$defs/range"},
                    "text": {"type": "string"},
                    "value": {"description": READ_TOOL_OUTPUT_OUTPUT_VALUE_DESCRIPTION},
                    "data_base64": {"type": "string"},
                    "subdivision_plan": {
                        "type": "object",
                        "properties": {
                            "range": {"$ref": "#/$defs/range"},
                            "chunk_bytes": {"type": "integer", "minimum": 0},
                            "chunk_count": {"type": "integer", "minimum": 0},
                            "selector_kind": {"type": "string"}
                        },
                        "required": ["range", "chunk_bytes", "chunk_count", "selector_kind"],
                        "additionalProperties": false
                    },
                    "child_selectors": {"type": "array", "items": {"$ref": "#/$defs/selector"}},
                    "continuation": {"$ref": "#/$defs/selector"},
                    "message": {"type": "string"}
                },
                "required": ["selector", "status", "complete"],
                "additionalProperties": false
            },
            "search_result": {
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "regex": {"type": "boolean"},
                    "match_count_complete": {"type": "boolean", "description": READ_TOOL_OUTPUT_OUTPUT_MATCH_COUNT_COMPLETE_DESCRIPTION},
                    "start_byte": {"type": "integer", "minimum": 0},
                    "coverage_complete": {"type": "boolean", "description": READ_TOOL_OUTPUT_OUTPUT_COVERAGE_COMPLETE_DESCRIPTION},
                    "total_matches": {"type": "integer", "minimum": 0},
                    "matches_returned": {"type": "integer", "minimum": 0},
                    "remaining_match_count": {"type": "integer", "minimum": 0},
                    "search_exhausted": {"type": "boolean", "description": READ_TOOL_OUTPUT_OUTPUT_SEARCH_EXHAUSTED_DESCRIPTION},
                    "page_shortened": {"const": true, "description": READ_TOOL_OUTPUT_OUTPUT_PAGE_SHORTENED_DESCRIPTION},
                    "missing_context": {"type": "array", "items": {"$ref": "#/$defs/selector"}, "description": READ_TOOL_OUTPUT_OUTPUT_MISSING_CONTEXT_DESCRIPTION},
                    "enclosing_complete": {"type": "boolean", "description": READ_TOOL_OUTPUT_OUTPUT_ENCLOSING_COMPLETE_DESCRIPTION},
                    "matches": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "line": {"type": "integer", "minimum": 1},
                                "end_line": {"type": "integer", "minimum": 1},
                                "start_byte": {"type": "integer", "minimum": 0},
                                "end_byte": {"type": "integer", "minimum": 0},
                                "enclosing_item": {
                                    "type": "object",
                                    "description": enclosing_item_description(),
                                    "properties": {
                                        "qualified_name": {"type": "string", "description": READ_TOOL_OUTPUT_OUTPUT_QUALIFIED_NAME_DESCRIPTION}, "kind": {"type": "string"},
                                        "start_line": {"type": "integer", "minimum": 1},
                                        "end_line": {"type": "integer", "minimum": 1},
                                        "syntax_error": {"const": true, "description": SYNTAX_ERROR_HELP}
                                    },
                                    "required": ["kind", "start_line", "end_line"],
                                    "additionalProperties": false
                                }
                            },
                            "required": ["line", "end_line", "start_byte", "end_byte"],
                            "additionalProperties": false
                        }
                    },
                    "utf16_slices": {
                        "type": "object",
                        "description": READ_TOOL_OUTPUT_OUTPUT_UTF16_SLICES_DESCRIPTION,
                        "properties": {
                            "columns": {"type": "array", "items": {"type":"string"}},
                            "in_match_order": {"type":"array", "items":{"type":"array","minItems":4,"maxItems":4,"items":{"type":["integer","null"],"minimum":0}}}
                        },
                        "required": ["columns", "in_match_order"],
                        "additionalProperties": false
                    },
                    "hydrated_ranges": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "selector": {"$ref": "#/$defs/selector"},
                                "canonical_range": {"$ref": "#/$defs/range"},
                                "exact_bytes": {"type": "integer", "minimum": 0},
                                "shared": {"type": "boolean", "enum": [true], "description": READ_TOOL_OUTPUT_OUTPUT_SHARED_DESCRIPTION},
                                "text": {"type": "string"},
                                "data_base64": {"type": "string"}
                            },
                            "required": ["selector", "canonical_range", "exact_bytes"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["query", "start_byte", "coverage_complete", "total_matches", "matches_returned", "remaining_match_count", "matches", "hydrated_ranges"],
                "additionalProperties": false
            }
        }
    });
    let mut exact_result = schema["$defs"]["result"].clone();
    let mut search_result = exact_result.clone();
    let (search_selectors, exact_selectors): (Vec<_>, Vec<_>) = selector_schema
        .one_of
        .unwrap_or_default()
        .into_iter()
        .partition(|variant| {
            variant.properties.as_ref().is_some_and(|properties| {
                properties
                    .get("kind")
                    .and_then(|kind| kind.enum_values.as_ref())
                    .is_some_and(|values| {
                        values == &vec![serde_json::json!("search")]
                    })
            })
        });
    exact_result["properties"]["selector"] = serde_json::json!({"oneOf": exact_selectors});
    search_result["properties"]["selector"] = serde_json::json!({"oneOf": search_selectors});
    search_result["properties"]["value"] = serde_json::json!({"$ref": "#/$defs/search_result"});
    schema["$defs"]["result"] = serde_json::json!({"oneOf": [exact_result, search_result]});
    schema
}
