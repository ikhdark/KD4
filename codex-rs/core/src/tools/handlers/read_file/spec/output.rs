use codex_protocol::artifact::EnclosureStatus;
use codex_tool_artifacts::ToolOutputSelectorStatus;
use codex_tool_artifacts::source::ReadMode;
use codex_tool_artifacts::source::UNCHANGED_SELECTION_STATUS;
use codex_tool_artifacts::source::encoding::ClassificationConfidence;
use codex_tool_artifacts::source::encoding::ClassificationKind;
use codex_tool_artifacts::source::encoding::SelectorCoordinateSpace;
use codex_tool_artifacts::source::ranges::ByteEncoding;
use codex_tool_artifacts::source::structure::INVALID_SELECTOR_STATUS;
use codex_tools::JsonSchema;
use serde_json::json;

use super::super::unsupported::ClassificationScope;
use crate::tools::handlers::read_tool_output_spec::READ_TOOL_OUTPUT_MAX_SELECTORS;
use crate::tools::handlers::read_tool_output_spec::READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES;
use crate::tools::handlers::read_tool_output_spec::SYNTAX_ERROR_HELP;
use crate::tools::handlers::read_tool_output_spec::read_tool_output_output_schema;

pub(super) fn read_file_output_schema(selector: &JsonSchema) -> serde_json::Value {
    // Only the echoed result variants relax input bounds; recipes retain the original schema.
    let mut output = read_tool_output_output_schema(selector.clone());
    output["properties"]["results"]["description"] = json!(
        "Snapshot results are normalized: sorting, merging and deduplication can change order and count. Match echoed selectors and covered ranges, or use selector_bindings.selector_index and resolved_selectors for symbol/enclosing requests. Keep each result bound to its path and source hash; check status and completeness before using content. Sort resolved ranges before multi-range patches and recover only missing selections. Live pages carry each original selector_index and bind to file_revision rather than a snapshot hash."
    );
    output["properties"]["path"] = json!({"type": "string"});
    output["properties"]["environment_id"] = json!({"type":"string", "description":"Actual resolved execution environment, or host-context for host-owned sources."});
    output["properties"]["canonical_uri"] = json!({"type":"string", "description":"Canonical path URI in the resolved environment, or the host-owned locator."});
    output["properties"]["git_source"] = json!({"type":"object", "properties":{
        "repository_root":{"type":"string"}, "path":{"type":"string"},
        "commit_oid":{"type":"string"}, "blob_oid":{"type":"string"}},
        "required":["repository_root","path","commit_oid","blob_oid"], "additionalProperties":false});
    output["properties"]["requested_path"] = json!({"type":"string"});
    output["properties"]["resolved_path"] = json!({"type":"string"});
    output["properties"]["module_resolution"] = json!({"type":"object","description":"Verified Rust module declaration file and line, optional re-export site, and existing file. Navigation only; not proof of acquisition at requested_path."});
    output["properties"]["total_lines"] = json!({"type": "integer", "minimum": 0});
    output["properties"]["source_encoding"] = json!({"type":"string", "enum":["utf-16le","utf-16be"], "description":"Original encoding of a decoded snapshot; omitted for UTF-8. UTF-16 requires a BOM, which is omitted from the decoded snapshot; decoding is strict, not lossy."});
    output["properties"]["source_bytes"] = json!({"type":"integer", "minimum":0, "description":"Original file byte count, including the UTF-16 BOM; canonical_bytes counts the decoded UTF-8 snapshot instead."});
    output["properties"]["selector_encoding"] = json!({"const":"utf-8"});
    output["properties"]["selector_coordinate_space"] = json!({"type":"string", "enum":SelectorCoordinateSpace::ALL, "description":"Omitted for UTF-8 snapshots, whose selectors address canonical bytes. Decoded snapshot selectors, byte/search offsets, canonical_range and recovery address retained UTF-8 bytes, never original UTF-16 bytes or code units. Lines/structure refer to this decoded text. Live byte_ranges use source_bytes: original bytes, including with encoding:hex|base64."});
    output["properties"]["read_mode"] = json!({"enum":ReadMode::ALL, "description":"not_found records a settled observation of absence, not successful source acquisition."});
    output["properties"]["source_bytes_acquired"] = json!({"const":0, "description":"No bytes were acquired from the requested path. Returned only for read_mode:not_found."});
    output["properties"]["existing_paths"] = json!({"type":"array", "items":{"type":"string"}, "description":"With read_mode:not_found: possible existing paths, not verified replacements."});
    output["properties"]["classification"] = json!({"type":"object", "properties":{
        "kind":{"enum":ClassificationKind::ALL},
        "confidence":{"enum":ClassificationConfidence::ALL},
        "reason":{"type":"string"}, "encoding":{"type":"string"}},
        "required":["kind","confidence","reason"], "additionalProperties":false,
        "description":"Unsupported display text, not a definitive binary verdict. Confidence qualifies the stated classification; invalid UTF-8 alone has low confidence."});
    output["properties"]["literal_positions"] = json!({
        "type":"object", "additionalProperties":false,
        "description":"Optional diagnostics only on withheld NUL-free UTF-8. Zero-based request indices, exact non-overlapping literal counts from start_byte, bounded half-open original byte spans. Missing selectors have no observation. No text, selection success or inspection credit.",
        "required":["original_sha256","unit","context_included","searches"],
        "properties":{
            "original_sha256":{"type":"string","pattern":"^[0-9a-f]{64}$"},
            "unit":{"const":"original_byte"}, "context_included":{"const":false},
            "searches":{"type":"array","minItems":1,"maxItems":READ_TOOL_OUTPUT_MAX_SELECTORS,
                "items":{"type":"object","additionalProperties":false,
                    "required":["selector_index","start_byte","occurrences","offsets","omitted"],
                    "properties":{
                        "selector_index":{"type":"integer","minimum":0},
                        "start_byte":{"type":"integer","minimum":0},
                        "occurrences":{"type":"integer","minimum":0},
                        "omitted":{"type":"integer","minimum":0},
                        "offsets":{"type":"array","maxItems":codex_tool_artifacts::ARTIFACT_SEARCH_MAX_RESULTS,
                            "items":{"type":"array","minItems":2,"maxItems":2,"items":{"type":"integer","minimum":0}}}
                    }
                }
            }
        }
    });
    output["properties"]["intent"] = json!({"const":super::ReadIntent::Confined, "description":"Confined unsupported text has no live byte recovery."});
    output["properties"]["binary_recovery"] = json!({"type":"array", "minItems":ByteEncoding::ALL.len(), "maxItems":ByteEncoding::ALL.len(),
        "items":{"type":"object", "properties":{"tool":{"const":"read_file"},
            "arguments":{"type":"object", "properties":{
                "path":{"type":"string"}, "if_file_revision":{"type":"string"},
                "encoding":{"enum":ByteEncoding::ALL},
                "selectors":{"type":"array", "minItems":1, "maxItems":1, "items":selector}},
                "required":["path","encoding","selectors"], "additionalProperties":false}},
            "required":["tool","arguments"], "additionalProperties":false},
        "description":"Bounded original-byte preview recipes (at most 256 raw bytes); reread the current file, not a retained snapshot. Per-result byte-page recipes carry the observed file_revision; snapshot refusal recipes have no live-range revision yet."});
    output["properties"]["encoding"] = json!({"type":"string", "enum":ByteEncoding::ALL});
    let classification_schema = output["properties"]["classification"].clone();
    let binary_recovery_schema = output["properties"]["binary_recovery"].clone();
    if let Some(variants) = output["$defs"]["result"]["oneOf"].as_array_mut() {
        for variant in variants.iter_mut() {
            variant["properties"]["classification"] = classification_schema.clone();
            variant["properties"]["binary_recovery"] = binary_recovery_schema.clone();
            variant["properties"]["data_hex"] = json!({"type":"string", "description":"Lowercase hexadecimal of exactly canonical_range, two digits per source byte. Present only for encoding:hex; no text decoding."});
            variant["properties"]["selector_index"] = json!({"type":"integer", "minimum":0, "description":"Original selector index for live byte pages. I/O unions share one guarded revision; each result retains its own encoding boundaries."});
        }
        variants.push(json!({
            "type": "object",
            "properties": {
                "status": {"const": ToolOutputSelectorStatus::NotFound},
                "complete": {"const": false},
                "text": {"type": "string"}
            },
            "required": ["status", "complete", "text"],
            "additionalProperties": false
        }));
    }
    output["properties"]["file_bytes"] = json!({"type":"integer", "minimum":0});
    output["properties"]["snapshot_original_utf8"] = json!({"const":true, "description":"The Code Mode preview or full_snapshot represents original filesystem UTF-8 bytes, not decoded or rendered text. Does not certify whole-file delivery; check file_complete or finish immutable recovery."});
    output["properties"]["cwd_relative_path"] = json!({"type":"string", "description":"Exact path below the selected cwd for an absolute Code Mode snapshot. Navigation only, not authority for another read or write."});
    output["properties"]["readback_sha256"] = json!({"type":"string", "pattern":"^[0-9a-f]{64}$", "description":"Digest of original bytes delivered by a single complete byte range from zero through EOF. Omitted for partial, decoded, rendered, or non-byte selections. The digest alone is not a retention receipt."});
    output["properties"]["classification_scope"] = json!({"enum":[ClassificationScope::CompleteFile, ClassificationScope::Prefix], "description":"Bytes inspected for a non-display classification, not a format guarantee. Per-result live-page classification covers only canonical_range."});
    output["properties"]["inspected_bytes"] = json!({"type":"integer", "minimum":0});
    output["properties"]["file_revision"] = json!({"type":"string", "description":"Opaque opened-file identity/size/timestamps/change-time revision, not a content hash or retained snapshot. Pass as if_file_revision on later live pages."});
    output["properties"]["range_recovery"] = json!({"type":"object", "properties":{
        "tool":{"const":"read_file"}, "arguments":{"type":"object", "properties":{
            "path":{"type":"string"}, "if_file_revision":{"type":"string"},
            "encoding":{"type":"string", "enum":ByteEncoding::ALL},
            "selectors":{"type":"array", "minItems":1, "maxItems":READ_TOOL_OUTPUT_MAX_SELECTORS, "items":selector}},
            "required":["path","if_file_revision","selectors"], "additionalProperties":false}},
        "required":["tool","arguments"], "additionalProperties":false,
        "description":"Exact undelivered live byte extents, including oversized line suffixes. Pass arguments to read_file, NOT read_tool_output; a change refuses the page. Check separate search cursors and missing_context. No snapshot was retained."});
    output["properties"]["source_sha256"] = json!({"type": "string", "description": "SHA-256 of the complete original file bytes, including the UTF-16 BOM and bytes outside this page. For decoded UTF-16, canonical_sha256 hashes the distinct retained UTF-8 snapshot. Default attached UTF-8 HTML can still be rendered text: use explicit selectors for the original hash/bytes. A UTF-16 raw hash does not make decoded ranges suitable for codex-range patches."});
    output["properties"]["workspace_activity"] = json!({"type":"array", "description":"Advisory claims and recent intervening local session revisions. Never write authority."});
    output["properties"]["unchanged"] = json!({"const":true, "description":"The freshly read source representation matches if_source_hash and the requested selection resolved completely. No content, snapshot, recovery handle or acquisition evidence is delivered; complete and file_complete are false. This compares source identity, not prior selection coverage."});
    if let Some(statuses) = output["properties"]["selection_status"]["enum"].as_array_mut() {
        statuses.push(json!(UNCHANGED_SELECTION_STATUS));
    }
    output["properties"]["artifact_id"] = json!({"type": ["string", "null"], "description": "Immutable snapshot identity when retained; omitted or null for ordinary complete inline reads or unavailable storage. An active typed inspect:path obligation retains its acquisition identity even for a complete inline selection."});
    output["properties"]["canonical_sha256"]["description"] = json!(
        "SHA-256 of the retained selector snapshot. UTF-16 snapshots contain decoded UTF-8 without the BOM, so this differs from the original-byte source_sha256; omitted from presentation only when identical."
    );
    output["properties"]["delivered_selection_complete"]["description"] = json!(
        "Compatibility alias for complete; omitted from model presentation when identical."
    );
    if let Some(required) = output["required"].as_array_mut() {
        required.retain(|key| {
            !matches!(
                key.as_str(),
                Some(
                    "artifact_id"
                        | "canonical_bytes"
                        | "canonical_sha256"
                        | "delivered_selection_complete"
                        | "retained_bytes"
                        | "retained_artifact_complete"
                )
            )
        });
    }
    output["properties"]["retained_bytes"]["description"] = json!(
        "Retained source bytes; omitted in presentation only for inline-only reads with no artifact, zero retained bytes and no snapshot error."
    );
    output["properties"]["retained_artifact_complete"]["description"] = json!(
        "Whether all source bytes are retained; omitted alongside retained_bytes only for inline-only reads with no artifact (false)."
    );
    output["properties"]["file_complete"] = json!({"type": "boolean", "description": "The returned exact bytes and hydrated ranges cover the whole selected source representation in this tool result. This is acquisition coverage, not proof that enclosing script output displayed every byte or that the model semantically reviewed it. Retention, match coordinates, and recovery selectors alone do not establish coverage."});
    output["properties"]["selector_bindings"] = json!({"type":"array", "maxItems":READ_TOOL_OUTPUT_MAX_SELECTORS,
        "description":"Successful symbol/enclosing requests bound by their original zero-based selector index to exact snapshot ranges, before result sorting/merging. Resolution is not delivery: check results and completeness separately. Bound to canonical_sha256 (decoded UTF-8 for UTF-16); no source is duplicated. kind and optional qualified_name describe parser identity, not type resolution. Enclosure-only items and names over 1024 UTF-8 bytes omit qualified_name.",
        "items":{"type":"object", "properties":{
            "selector_index":{"type":"integer","minimum":0},
            "qualified_name":{"type":"string"},
            "kind":{"type":"string"},
            "parse_complete":{"type":"boolean","description":"Whether the parser indexed the whole source without syntax recovery; exact source delivery is separate."},
            "start_line":{"type":"integer","minimum":1},
            "end_line":{"type":"integer","minimum":1},
            "syntax_error":{"const":true, "description":SYNTAX_ERROR_HELP},
            "resolved_selectors":{"type":"array","minItems":1,"maxItems":1,"items":selector}},
            "required":["selector_index","resolved_selectors"],"additionalProperties":false}});
    output["properties"]["selector_errors"] = json!({"type":"array", "maxItems":READ_TOOL_OUTPUT_MAX_SELECTORS,
        "description":"Per-selector structural failures; successful results share this snapshot. Candidate selectors address exact source ranges or the outline; they do not establish symbol identity or enclosure.",
        "items":{"type":"object", "properties":{
            "selector_index":{"type":"integer","minimum":0}, "selector":{"type":"object","description":"Original selector when it fits; an excerpt otherwise. Use selector_index to retry the original."},
            "selector_excerpt":{"const":true},
            "parse_complete":{"type":"boolean","description":"Whether the parser completed without syntax recovery."},
            "enclosure_status":{"type":"string","enum":EnclosureStatus::ALL,"description":"Failed enclosing lookup only. not_found requires a complete index and lookup; it does not establish line delivery."},
            "status":{"const":INVALID_SELECTOR_STATUS}, "complete":{"const":false}, "message":{"type":"string"},
            "source_sha256":{"type":"string", "description":"Compatibility field for this diagnostic's canonical snapshot hash, not the original UTF-16 byte hash."}, "omitted_candidates":{"type":["integer","null"],"minimum":0,"description":"Undelivered candidates, or null if the scan was incomplete."},
            "candidates":{"type":"array","maxItems":8,"items":{"type":"object","properties":{
                "qualified_name":{"type":"string"}, "selector":selector},
                "required":["qualified_name","selector"],"additionalProperties":false}}},
            "required":["selector_index","selector","status","complete","message","source_sha256","candidates","omitted_candidates"],
            "additionalProperties":false}});
    for field in ["selector_errors_omitted", "selector_bindings_omitted"] {
        output["properties"][field] = json!({"type":"integer", "minimum":0,
            "description":"Diagnostic entries omitted only from direct delivery to fit its exact budget; omitted diagnostics are not complete selector coverage."});
    }
    output["properties"]["delivery_note"] = json!({"type":"string"});
    // The proof has the same shape as recovery; file reads also advertise the epoch bound.
    let proof = &mut output["properties"]["criterion_evidence"];
    proof["description"] = json!(
        "Optional task-owned native proof of complete original-byte current source acquisition. Not semantic correctness or permission to write."
    );
    proof["properties"]["evidence_epoch"]["maximum"] = json!(u64::MAX);
    output["properties"]["inspection_proof_error"] = json!({
        "type":"string", "description":"The source-proof owner did not record this acquisition. The returned content is separate."
    });
    output["properties"]["continuation"] =
        serde_json::to_value(selector).unwrap_or_default();
    output["properties"]["recovery"] = json!({
        "type": "object",
        "description": "Immutable continuation hint: snapshot binds the retained selector representation; remaining_selectors lists the admitted first batch. Call tools.read_tool_output(recovery.arguments) when present; never rerun the producer. If omitted_selectors is nonzero, arguments may be absent. Batch uncovered selectors against snapshot.artifact_id: page continuation, incomplete rows' search value.missing_context, child_selectors for errors or empty search hydration (include any byte suffix through canonical_range.end), and continuations not covered by exact children. Limit successful search continuations to remaining matches on the requested page. Follow each recovery continuation. Completeness describes this receipt, not future recovery.",
        "properties": {
            "tool": {"const": "read_tool_output"},
            "snapshot": {"type":"object", "properties":{
                "artifact_id":{"type":"string"}, "canonical_sha256":{"type":"string"},
                "canonical_bytes":{"type":"integer", "minimum":0}},
                "required":["artifact_id","canonical_sha256","canonical_bytes"], "additionalProperties":false},
            "selection_complete": {"type":"boolean"},
            "file_complete": {"type":"boolean"},
            "retained_artifact_complete": {"type":"boolean"},
            "remaining_selectors": {"type":"array", "maxItems":READ_TOOL_OUTPUT_MAX_SELECTORS, "items":selector},
            "remaining_selector_source": {"const":"read_file_result_v1"},
            "omitted_selectors": {"type":"integer", "minimum":0},
            "arguments": {
                "type": "object",
                "properties": {
                    "artifact_id": {"type": "string"},
                    "selectors": {"type": "array", "items": selector, "minItems": 1, "maxItems": READ_TOOL_OUTPUT_MAX_SELECTORS},
                    "max_bytes": {"type":"integer", "minimum":1, "maximum":READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES,
                        "description":"Code-mode recipes retain the script payload budget; direct recipes keep the default display-sized cap."}
                },
                "required": ["artifact_id", "selectors"],
                "additionalProperties": false
            }
        },
        "required": ["tool", "snapshot", "selection_complete", "file_complete", "retained_artifact_complete", "remaining_selectors"],
        "additionalProperties": false
    });
    output["properties"]["page_selectors"] = json!({
        "type": "array", "maxItems": 8, "items": selector,
        "description": "First up to eight independent pages of continuation, in source order. Fetch in parallel; continuation retains the full remaining extent."
    });
    output["properties"]["snapshot_error"] = json!({"type": "string", "description": "Snapshot storage failed; inline evidence is still valid, but no recovery handle or continuation is available."});
    output["allOf"] = json!([{
        "if":{"required":["read_mode"], "properties":{"read_mode":{"const":ReadMode::ByteRanges}}},
        "then":{"required":["file_bytes","file_revision","retained_bytes","retained_artifact_complete"]},
        "else":{"if":{"required":["read_mode"], "properties":{"read_mode":{"const":ReadMode::UnsupportedText}}},
            "then":{"required":["file_bytes","classification","retained_bytes","retained_artifact_complete"],
                "anyOf":[{"required":["binary_recovery"]},
                    {"required":["intent","delivery_note"],"properties":{"retained_artifact_complete":{"const":false}}},
                    {"required":["artifact_id","source_sha256","canonical_bytes"],
                        "properties":{"artifact_id":{"type":"string"},"retained_artifact_complete":{"const":true}}}]},
            "else":{"if":{"required":["read_mode"], "properties":{"read_mode":{"const":ReadMode::NotFound}}},
                "then":{"required":["delivery_note","existing_paths","source_bytes_acquired"]},
                "else":{"required":["source_sha256","canonical_bytes","total_lines"]}}}
    }]);
    #[expect(
        clippy::expect_used,
        reason = "read_tool_output_output_schema constructs an object with a required array"
    )]
    output["required"]
        .as_array_mut()
        .expect("object schema")
        .extend([json!("path"), json!("file_complete")]);
    output
}
