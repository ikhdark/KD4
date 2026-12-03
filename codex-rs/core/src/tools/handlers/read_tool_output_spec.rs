use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;
use serde_json::Number;
use std::collections::BTreeMap;

use crate::tools::command_output_artifact::ARTIFACT_SEARCH_MAX_CONTEXT_LINES;
use crate::tools::command_output_artifact::ARTIFACT_SEARCH_MAX_QUERY_BYTES;
use crate::tools::command_output_artifact::ARTIFACT_SEARCH_MAX_RESULTS;
use crate::tools::command_output_artifact::ARTIFACT_REGEX_MAX_SEARCH_BYTES;
use crate::tools::command_output_artifact::ARTIFACT_TAIL_DEFAULT_BYTES;
use crate::tools::command_output_artifact::ARTIFACT_TAIL_DEFAULT_LINES;
use crate::tools::command_output_artifact::ARTIFACT_TAIL_MAX_BYTES;
use crate::tools::command_output_artifact::ARTIFACT_TAIL_MAX_LINES;

pub(crate) const READ_TOOL_OUTPUT_TOOL_NAME: &str = "read_tool_output";
pub(crate) const READ_TOOL_OUTPUT_MAX_BYTES: usize = 16_384;
pub(crate) const READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES: usize = 1024 * 1024;
pub(crate) const READ_TOOL_OUTPUT_MAX_SELECTORS: usize = 64;
pub(crate) const READ_TOOL_OUTPUT_MAX_LEGACY_RANGES: usize = READ_TOOL_OUTPUT_MAX_SELECTORS;

/// Eager prompt projection of the recovery contract; resolve_tool keeps the complete text.
pub(crate) const EAGER_READ_TOOL_OUTPUT_DESCRIPTION: &str = "Read a saved tool-output snapshot without rerunning the tool: `await tools.read_tool_output({artifact_id, selectors:[{kind:\"lines\",start:1978,end:1978},{kind:\"search\",query:\"x\"}]})`, with artifact_id from recovery.arguments, raw_output_artifact_id or output_reference. For known records select them directly and batch the selections; recovery.arguments is the ready call for every omitted range, which a task rarely needs whole. Use complete:true with status:\"ok\" on each results[] row; it echoes its selector and holds exact text, so a line keeps its terminator (often CRLF on Windows; trim it when the line itself is the value), or for search value.hydrated_ranges; a complete search page can still have more matches. Command logs take bytes, lines, tail, search and structured selectors, not section or json_pointer; a running command's artifact is not readable until it exits, so resume its live handle first. A line that cannot fit returns an exact byte continuation in this artifact; use it rather than read_file. Only if a selection the task needs comes back incomplete, continue in-cell from remaining_selectors while continuation_stop.resumable holds, keeping successful siblings, and report non-resumable gaps instead of looping. Print only needed evidence, and never rerun the producer merely to recover output. Use `resolve_tool(\"read_tool_output\").section(\"selection_receipt\")` for delivery fields, `section(\"structured\")` for structured selectors, and `section(\"arguments\")` for source_thread_id, audit_only and exact limits.";

pub(crate) fn tool_output_selector_schema() -> JsonSchema {
    let mut schema = selector_schema();
    if let Some(variants) = &mut schema.one_of {
        variants.push(selector_variant(
            "tail",
            BTreeMap::from([
                ("lines".into(), bounded_integer(1, ARTIFACT_TAIL_MAX_LINES as u64,
                    format!("Last LF-delimited lines; default {ARTIFACT_TAIL_DEFAULT_LINES}, cap {ARTIFACT_TAIL_MAX_LINES}. Nonempty unterminated EOF counts as a line; a final LF adds no empty line. CRLF bytes are preserved."))),
                ("max_bytes".into(), bounded_integer(1, ARTIFACT_TAIL_MAX_BYTES as u64,
                    format!("Maximum suffix source bytes; default {ARTIFACT_TAIL_DEFAULT_BYTES}, cap {ARTIFACT_TAIL_MAX_BYTES}, also limited by the call's remaining max_bytes. Command logs seek to this EOF window plus at most one lookbehind byte; snapshots reuse authenticated bytes. A clipped first line is returned, with exact canonical_range and base64 for split UTF-8/binary. value reports lines_returned, first_line_partial, last_line_unterminated, requested_lines_complete and window_bytes. complete means the bounded suffix was delivered, not that all requested lines fit. child_selectors address the preceding prefix without auto-fetching it."))),
            ]),
            vec![],
        ));
    }
    schema
}

pub(crate) fn file_selector_schema() -> JsonSchema {
    let mut schema = tool_output_selector_schema();
    if let Some(variants) = &mut schema.one_of
        && let Some(section) = variants.iter_mut().find(|variant| {
            variant
                .properties
                .as_ref()
                .and_then(|properties| properties.get("kind"))
                .and_then(|kind| kind.enum_values.as_ref())
                .is_some_and(|values| values == &[serde_json::json!("section")])
        })
        && let Some(id) = section
            .properties
            .as_mut()
            .and_then(|properties| properties.get_mut("id"))
    {
        id.description = Some("Use outline to list Rust/Python items or Markdown headings, then a returned ID for exact source including descendants. An outline page gives names, signatures, lines, tests, explicit module paths and unverified linked_path_candidates, or heading titles, levels, parent IDs and exact heading/section byte ranges. Duplicate Markdown titles have distinct IDs; ATX/Setext headings are recognized outside code blocks. Imports are not listed; the first page gives their line runs as import_ranges. Verify module candidates through the selected filesystem only when following them. IDs are source-hash-bound; read_tool_output preserves them on the original snapshot. Ordinary reads do not parse code.".to_string());
    }
    if let Some(variants) = &mut schema.one_of {
        variants.push(selector_variant(
            "symbol",
            BTreeMap::from([("name".to_string(), JsonSchema::string(Some(
                "Unique Rust/Python item name, optionally qualified (Type::method, <Type as Trait>::method, module::Type::method, or Class.method). Exact qualified names precede suffix matches. Rust impl blocks use impl Type or impl Trait for Type, optionally module-qualified; duplicate blocks remain ambiguous. Batch known symbols and enclosing searches to avoid search-then-read calls. No type resolution or macro expansion; text hits are not semantic references.".to_string(),
            )))]),
            vec!["name"],
        ));
        variants.push(selector_variant(
            "enclosing",
            BTreeMap::from([("line".to_string(), bounded_integer(1, u64::MAX,
                "One-based line in the smallest enclosing Rust/Python item. Returns complete source lines, including Rust docs/attributes or Python decorators.".to_string(),
            ))]),
            vec!["line"],
        ));
    }
    schema
}

fn selector_schema() -> JsonSchema {
    let mut variants = vec![
        selector_variant(
            "bytes",
            BTreeMap::from([
                (
                    "start".to_string(),
                    bounded_integer(0, u64::MAX, "Zero-based start byte.".to_string()),
                ),
                (
                    "end".to_string(),
                    bounded_integer(0, u64::MAX, "Exclusive end byte.".to_string()),
                ),
            ]),
            vec!["start", "end"],
        ),
        selector_variant(
            "lines",
            BTreeMap::from([
                (
                    "start".to_string(),
                    bounded_integer(1, u64::MAX, "One-based first line.".to_string()),
                ),
                (
                    "end".to_string(),
                    bounded_integer(1, u64::MAX, "Inclusive last line.".to_string()),
                ),
            ]),
            vec!["start", "end"],
        ),
    ];
    variants.push(selector_variant(
        "section",
        BTreeMap::from([(
            "id".to_string(),
            JsonSchema::string(Some(
                "Stable section ID advertised by the original projection. A Rust/Python or Markdown snapshot saved with an outline lists source-bound item IDs at id outline; select a returned ID for exact source.".to_string(),
            )),
        )]),
        vec!["id"],
    ));
    variants.push(selector_variant(
        "json_pointer",
        BTreeMap::from([(
            "pointer".to_string(),
            JsonSchema::string(Some(
                "RFC 6901 pointer; the empty string selects the root.".to_string(),
            )),
        )]),
        vec!["pointer"],
    ));
    variants.push(selector_variant(
        "structured",
        BTreeMap::from([
            ("format".into(), JsonSchema::string_enum(["json", "jsonl", "csv", "tsv"].map(serde_json::Value::from).to_vec(), Some("Input format. JSON selects an array or one object; JSONL uses physical lines (blank lines are malformed); CSV/TSV require unique nonempty headers and return strings. JSON/CSV/TSV are limited to 16 MiB; JSONL streams with an 8 MiB per-line limit.".into()))),
            ("fields".into(), bounded_array(JsonSchema::string(None), 0, 64, "RFC 6901 pointers to project; omitted/empty returns whole rows. Projected objects use pointer strings as keys and omit missing fields (explicit null is preserved).".into())),
            ("filters".into(), bounded_array(JsonSchema::object(BTreeMap::from([
                ("pointer".into(), JsonSchema::string(Some("RFC 6901 pointer within each row; empty selects the row.".into()))),
                ("op".into(), JsonSchema::string_enum(["eq", "ne", "lt", "le", "gt", "ge", "contains", "exists", "missing"].map(serde_json::Value::from).to_vec(), None)),
                ("value".into(), JsonSchema { description: Some("Required JSON operand except for exists/missing, where it must be omitted. eq/ne use typed JSON equality; ordering compares strings or numbers without coercion; contains accepts string substrings or array members. Missing fields fail every comparison, including ne. Numbers are ordered exactly as decimals; a numeric operand over 4096 bytes or with an exponent beyond +/-4096 rejects the selector.".into()), ..Default::default() }),
            ]), Some(vec!["pointer".into(), "op".into()]), Some(false.into())), 0, 64, "All predicates must match; applied before projection, after row-range selection.".into())),
            ("start_row".into(), bounded_integer(1, u64::MAX, "One-based input row before filtering; default 1. CSV/TSV exclude the header and count parsed records (quoted newlines stay in one record).".into())),
            ("end_row".into(), bounded_integer(1, u64::MAX, "Inclusive input row; omitted reads to EOF.".into())),
            ("max_rows".into(), bounded_integer(1, 1000, "Maximum returned rows plus reported malformed rows; default 100. Response budgets may shorten a page. complete means this page was delivered; follow continuation until value.rows_exhausted. Counts describe only scanned rows in this page, not the whole source.".into())),
            ("malformed_rows".into(), JsonSchema::string_enum(["error", "skip", "report"].map(serde_json::Value::from).to_vec(), Some("Default error rejects the current selection with its row number; skip counts malformed rows; report also returns row/error entries. Applies to selected input rows, before filters. Invalid documents/headers and I/O failures always reject; successful sibling selectors survive.".into()))),
            ("pointer".into(), JsonSchema::string(Some("JSON-only RFC 6901 pointer selecting the input array/object; default root. Must be omitted/empty for JSONL/CSV/TSV.".into()))),
        ]),
        vec!["format"],
    ));
    variants.push(
            selector_variant(
                "search",
                BTreeMap::from([
                    (
                        "query".to_string(),
                        JsonSchema::string(Some(format!(
                            "Fixed string by default, or byte-regex pattern with regex:true; at most {ARTIFACT_SEARCH_MAX_QUERY_BYTES} UTF-8 bytes."
                        ))),
                    ),
                    (
                        "regex".to_string(),
                        JsonSchema::boolean(Some(format!("Defaults to false; Rust byte-regex syntax without lookaround or backreferences, with (?m) needed for ^/$ line anchors. ASCII classes/case folding by default (inline Unicode flags allowed). At most {ARTIFACT_REGEX_MAX_SEARCH_BYTES} retained subject bytes, 1 MiB compiled/DFA limits and nesting limit 64. Non-overlapping matches; encountering a zero-width match rejects the selector. Anchors/boundaries refer to the original subject, not start_byte. Examines at most max_results+1 matches per page; match_count_complete:false makes total_matches/remaining_match_count lower bounds. Follow continuation, not the producer."))),
                    ),
                    (
                        "exact_match_count".to_string(),
                        JsonSchema::boolean(Some("Literal search counts all remaining matches by default. Set false for a bounded page; total_matches and remaining_match_count are lower bounds when match_count_complete is false. Regex always uses bounded counting.".to_string())),
                    ),
                    (
                        "case_insensitive".to_string(),
                        JsonSchema::boolean(Some("Match ASCII letters without regard to case; defaults to false. Non-ASCII bytes remain exact unless a regex explicitly enables Unicode.".to_string())),
                    ),
                    (
                        "enclosing".to_string(),
                        JsonSchema::boolean(Some("Also hydrate complete enclosing Rust/Python items for this bounded page; defaults to false. Continuations preserve this option. Non-item hits retain ordinary context; check enclosing_complete and selector errors.".to_string())),
                    ),
                    (
                        "start_byte".to_string(),
                        bounded_integer(
                            0,
                            u64::MAX,
                            "Zero-based byte at which to begin searching.".to_string(),
                        ),
                    ),
                    (
                        "max_results".to_string(),
                        bounded_integer(
                            1,
                            u64::MAX,
                            format!(
                                "Maximum matches to index; defaults to 20 and is capped at {ARTIFACT_SEARCH_MAX_RESULTS}."
                            ),
                        ),
                    ),
                    (
                        "context_lines".to_string(),
                        bounded_integer(
                            0,
                            u64::MAX,
                            format!(
                                "Lines of context to include in returned exact line selectors; defaults to 3 and is capped at {ARTIFACT_SEARCH_MAX_CONTEXT_LINES}."
                            ),
                        ),
                    ),
                ]),
                vec!["query"],
            )
    );
    JsonSchema::one_of(
        variants,
        Some("Ordered search or exact-select operations over the original artifact.".to_string()),
    )
}

pub(crate) fn create_read_tool_output_tool() -> ToolSpec {
    let selector_schema = tool_output_selector_schema();
    let artifact_id = JsonSchema::string(Some(
        "Opaque UUID retained by this thread, or by the verified descendant named by source_thread_id.".to_string(),
    ));
    let selectors = bounded_array(
        selector_schema.clone(),
        1,
        READ_TOOL_OUTPUT_MAX_SELECTORS as u64,
        "Exact duplicates and overlapping or adjacent same-kind ranges are normalized into stable canonical source order.".to_string(),
    );

    let flag = |value| JsonSchema {
        enum_values: Some(vec![serde_json::json!(value)]),
        ..JsonSchema::boolean(None)
    };
    let array = || JsonSchema::array(JsonSchema::default(), None);
    let line = || bounded_integer(1, usize::MAX as u64, "One-based line in the retained artifact.".into());
    // Null has the same effect as omission for the decoder's Option fields.
    let content = JsonSchema {
        one_of: Some(vec![
            JsonSchema::object(BTreeMap::from([
                ("selectors".into(), array()),
                ("start_line".into(), JsonSchema::null(None)),
                ("end_line".into(), JsonSchema::null(None)),
                ("ranges".into(), JsonSchema::null(None)),
            ]), Some(vec!["selectors".into()]), None),
            JsonSchema::object(BTreeMap::from([
                ("selectors".into(), JsonSchema::null(None)),
                ("start_line".into(), JsonSchema::null(None)),
                ("end_line".into(), JsonSchema::null(None)),
                ("ranges".into(), array()),
            ]), Some(vec!["ranges".into()]), None),
            JsonSchema::object(BTreeMap::from([
                ("selectors".into(), JsonSchema::null(None)),
                ("ranges".into(), JsonSchema::null(None)),
            ]), None, None),
        ]),
        ..JsonSchema::object(BTreeMap::from([("audit_only".into(), flag(false))]), None, None)
    };
    let audit = JsonSchema::object(BTreeMap::from([
        ("audit_only".into(), flag(true)),
        ("selectors".into(), JsonSchema::null(None)),
        ("start_line".into(), JsonSchema::null(None)),
        ("end_line".into(), JsonSchema::null(None)),
        ("ranges".into(), JsonSchema::null(None)),
        ("max_bytes".into(), JsonSchema::null(None)),
        ("cell_recovery".into(), flag(false)),
    ]), Some(vec!["audit_only".into()]), None);

    ToolSpec::Function(ResponsesApiTool {
        name: READ_TOOL_OUTPUT_TOOL_NAME.to_string(),
        description: "Read a saved tool-output snapshot without rerunning the tool. Artifacts default to this thread. An ancestor may supply source_thread_id to read a verified descendant's retained evidence without waking it; peers, ancestors and unrelated threads remain inaccessible. Keep source_thread_id on every continuation. An ID alone grants no access. Batch known searches or selections in one call to share authenticated snapshot validation. With no selectors, audit or legacy range, read the bounded first line window. Search results include matching text in results[].value.hydrated_ranges; a complete search page can still have more matches. Returns exact text or data_base64 for arbitrary bytes up to max_bytes plus continuation metadata; a selected line keeps its terminator (often CRLF on Windows), so trim it when the line itself is the value; complete indicates requested-selection delivery, not full capture or current workspace freshness. Command logs and indexed snapshots share bounded fixed-string/regex search, match coordinates, context and continuations. Command-log search is limited to 16 MiB retained bytes (regex: 1 MiB); larger logs retain streaming bytes, lines, bounded tail and structured extraction. tail selects the last lines within a byte cap; its exact canonical_range and partial-line metadata permit prefix recovery through child_selectors without automatic prefix reads. Command logs do not support section or json_pointer. A running command's artifact is not readable until it exits; resume its live handle first. A line that cannot fit returns an exact byte continuation for the remaining selection in this same artifact; use that continuation rather than read_file, which requires a bounded whole-file text snapshot. Source snapshots retain advanced selectors. UTF-16 read_file snapshots retain decoded UTF-8 without the BOM: every recovery selector and canonical_sha256/canonical_bytes addresses that decoded snapshot, not original UTF-16 bytes, code units or the original-byte source_sha256. Capture gaps and disk failures remain explicitly incomplete. A raw command log can still deliver retained bytes when canonical_sha256 is null; those bytes do not establish authenticated producer identity. Check retained_artifact_complete and continuation_stop.reason/resumable; remaining_selectors lists the exact unfinished selections across all siblings; preserve successful siblings and recover only required missing selections. For known records, select their ranges/searches directly; an advertised whole-log recovery is not a requirement to read unrelated bytes. Recover task-required missing selections in-cell before returning; follow their resumable continuations while ranges advance, and report non-resumable failures or gaps instead of looping. For a required full 753-line diff with lines 1-24 delivered, recover lines 25-753 from the saved artifact in that same cell. Consume pages in-script and print only needed evidence to avoid another enclosing display truncation; do not raise default limits or dump huge results. Never rerun the producer merely to recover output.".to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema {
            one_of: Some(vec![content, audit]),
            ..JsonSchema::object(
            BTreeMap::from([
                ("artifact_id".to_string(), artifact_id),
                ("source_thread_id".into(), JsonSchema::string(Some("Optional artifact owner thread UUID. Only this thread or its verified descendants are authorized. No worker wake or permission transfer. Retain this argument on every continuation; foreign evidence does not acquire current-source inspection credit.".into())).allow_null()),
                ("audit_only".to_string(), JsonSchema::boolean(Some(
                    "Audit this handle without content: identity/authenticity, thread ownership/access, logical retained bytes versus unique physical file allocation (shared backing counted once within the thread/store), and known eviction reasons with affected recovery references/selectors. Eviction receipts cover only this process's last 128 evictions; missing reasons and remaining required work are unknown. Physical observations are non-atomic and exclude filesystem metadata/block-level sharing; artifact physical totals are not additive. Use alone with artifact_id; cannot combine with selectors or delivery controls. No retention lease, acquisition receipt or cross-thread access is created.".into(),
                ))),
                ("selectors".to_string(), selectors.allow_null()),
                ("start_line".into(), line().allow_null()),
                ("end_line".into(), line().allow_null()),
                ("ranges".into(), bounded_array(
                    JsonSchema::object(BTreeMap::from([
                        ("start_line".into(), line()),
                        ("end_line".into(), line()),
                    ]), Some(vec!["start_line".into(), "end_line".into()]), Some(false.into())),
                    1, READ_TOOL_OUTPUT_MAX_LEGACY_RANGES as u64,
                    "Legacy bounded line ranges. Use instead of selectors or start_line/end_line; all lines are one-based and each end is inclusive.".into(),
                ).allow_null()),
                ("max_bytes".to_string(), bounded_integer(1, usize::MAX as u64,
                    format!("Maximum delivered source bytes. Direct calls default to and are capped at {READ_TOOL_OUTPUT_MAX_BYTES}. Code-mode scripts default to {READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES} bytes and automatically drain selected continuations within that source budget, a 1 MiB serialized payload cap, and 64 continuation pages; an explicit smaller limit is preserved. Print only needed evidence. Metadata/escaping can produce a smaller page with a structured resumable stop.")).allow_null()),
                ("cell_recovery".to_string(), JsonSchema::boolean(Some(
                    "Set by a truncated exec cell's recovery.arguments: the read gets room in its cell beyond the output budget, up to the exec ceiling.".to_string(),
                ))),
            ]),
            Some(vec!["artifact_id".to_string()]),
            Some(false.into()),
            )
        },
        output_schema: Some({
            let mut schema = serde_json::json!({"anyOf": [
            read_tool_output_output_schema(selector_schema),
            {"type":"object","properties":{
                "kind":{"const":"evidence_handle_audit"},
                "artifact_id":{"type":"string"},
                "owner_thread_id":{"type":["string","null"]},
                "access":{"enum":["readable","other_thread","unavailable","invalid","writing"]},
                "reason":{"type":"string"},
                "content_delivered_by_check":{"const":false},
                "content_examined_by_check":{"const":false},
                "identity":{"type":"object","description":"Producer identity and its verification level, not current-source freshness. Command-log origins remain explicitly unverified."},
                "retention":{"type":"object","properties":{
                    "observed":{"enum":["retained","unknown"]},
                    "guarantee":{"const":"point_in_time_only"},"indefinite":{"const":false},
                    "retained_bytes":{"type":"integer","minimum":0},
                    "retained_artifact_complete":{"type":"boolean"},
                    "unavailable_ranges":{"type":"array","items":{"type":"object"}},
                    "pressure":{"type":"object"},
                    "recovery_obligation":{"type":"object"}
                },"required":["observed","guarantee","indefinite"],"additionalProperties":false},
                "message":{"type":"string"},
                "recovery":{"type":"object","description":"Same-owner bounded content recipe, audit retry after cause changes, or an owning-thread recovery instruction. Failed audits preserve the requested handle; no permission transfer."}
            },"required":["kind","artifact_id","owner_thread_id","access","retention","message","recovery"],"additionalProperties":false}
            ]});
            // Recovery selectors use root-relative references. Adding an audit
            // branch must not strand their definitions inside the first arm.
            if let Some(definitions) = schema["anyOf"][0].as_object_mut()
                .and_then(|recovery| recovery.remove("$defs"))
            {
                schema["$defs"] = definitions;
            }
            schema
        }.into()),
    })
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
            "source_thread_id": {"type": "string", "description": "Verified descendant artifact owner; retain this argument on subsequent selections/continuations."},
            "canonical_sha256": {"type": ["string", "null"], "description": "Canonical snapshot digest, or null when the raw command log reader cannot supply a digest. A raw command log remains historically unverified even when it has a digest."},
            "historical_authenticity": {"type": "string", "enum": ["authenticated", "unverified"], "description": "Whether retained bytes match a producer-time digest. Independent of complete delivery, full capture, or current workspace freshness. Missing legacy receipts are unverified."},
            "canonical_bytes": {"type": "integer", "minimum": 0},
            "retained_bytes": {"type": "integer", "minimum": 0},
            "complete": {"type": "boolean"},
            "selection_status": {"type": "string", "enum": ["complete", "partial", "failed"], "description": "Requested-page delivery, not transport success or whole-file coverage. Partial and failed batches retain all successful siblings."},
            "retained_artifact_complete": {"type": "boolean", "description": "All canonical snapshot bytes are retained (decoded UTF-8 for UTF-16 read_file sources). This does not imply original encoded bytes are retained or the requested selection was delivered."},
            "delivered_selection_complete": {"type": "boolean", "description": "All requested selectors were delivered completely; legacy complete has the same meaning."},
            "criterion_evidence": {
                "type": "object",
                "description": "Durable source_inspection evidence reference for the original active typed attempt's exact inspect:path obligation, after all exact native snapshot bytes were acquired and the authorized current file matched its hash. Also discoverable in get_agent_task's result.task.validation_calls (without attempt_id). Search hydration, listings and retained bytes alone are not acquisition; this is not semantic correctness or a continuing freshness guarantee.",
                "properties": {
                    "call_id": {"type": "string"}, "workspace_id": {"type": "string"},
                    "evidence_epoch": {"type": "integer", "minimum": 0},
                    "kind": {"const": "source_inspection"}
                },
                "required": ["call_id", "workspace_id", "evidence_epoch", "kind"],
                "additionalProperties": false
            },
            "inspection_proof_error": {"type": "string", "description": "The native selection remains usable, but source-inspection proof could not be published (for example, the source changed or persistence failed). Never interpret this as an acquisition receipt."},
            "unavailable_ranges": {"type": "array", "items": {"$ref": "#/$defs/range"}},
            "results": {"type": "array", "items": {"$ref": "#/$defs/result"}},
            "continuation_stop": {
                "type": "object",
                "properties": {
                    "version": {"type": "integer", "enum": [1]},
                    "reason": {"type": "string", "enum": [
                        "budget", "page_limit", "cancelled", "identity_drift", "incomplete_owner_result",
                        "invalid_selector", "selector_not_found", "page_read_error", "repeated_selector", "no_progress"
                    ]},
                    "selector": {"anyOf": [{"$ref": "#/$defs/selector"}, {"type": "null"}]},
                    "resumable": {"type": "boolean"},
                    "remaining_selectors": {"type": "array", "items": {"$ref": "#/$defs/selector"}, "description": "Exact unfinished selections across all original owners, excluding delivered fragments. Keep artifact_id and source_thread_id; never rerun the producer. A search cursor for a new page is not automatically widened into this selection."},
                    "message": {"type": "string"},
                    "page_selectors": {"type": "array", "maxItems": 8, "items": {"$ref": "#/$defs/selector"}, "description": "First up to eight independent pages of the unconsumed selector. Fetch in parallel; selector still describes the full remainder."}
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
                    "status": {"type": "string", "enum": ["ok", "selector_too_large", "aggregate_omitted", "not_found", "invalid"]},
                    "complete": {"type": "boolean"},
                    "exact_bytes": {"type": "integer", "minimum": 0},
                    "canonical_range": {"$ref": "#/$defs/range"},
                    "text": {"type": "string"},
                    "value": {"description": "Exact selected JSON value, search_result, tail metadata (lines_returned, first_line_partial, last_line_unterminated, requested_lines_complete, window_bytes), or a structured page: rows [{row,value}], errors [{row,message}], malformed_rows and rows_scanned counts, rows_exhausted, coverage_complete. Structured values are projections, not exact source-byte acquisition; continuation resumes the same selection at the next unconsumed input row. A full JSONL page can carry a continuation when an EOF probe cannot confirm exhaustion; reading that row may still fail on the continuation."},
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
                    "match_count_complete": {"type": "boolean", "description": "For regex and bounded literal pages, false means total_matches and remaining_match_count are lower bounds from bounded lookahead, not full-source counts. Literal searches count exactly by default; exact_match_count:false permits bounded counting. Independent of source coverage and page delivery."},
                    "start_byte": {"type": "integer", "minimum": 0},
                    "coverage_complete": {"type": "boolean", "description": "The original source is fully retained. False means zero matches cannot establish absence; counts describe only retained bytes from start_byte."},
                    "total_matches": {"type": "integer", "minimum": 0},
                    "matches_returned": {"type": "integer", "minimum": 0},
                    "remaining_match_count": {"type": "integer", "minimum": 0},
                    "search_exhausted": {"type": "boolean", "description": "No matches remain after this page within retained source. Independent of requested-page complete and coverage_complete."},
                    "enclosing_complete": {"type": "boolean", "description": "When enclosing was requested, all enclosing sections for returned hits were resolved and hydrated. False never claims ordinary context is a complete item."},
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
                                    "description": "With enclosing:true, the smallest Rust/Python item containing the hit; parser-derived, not type resolution. Absent for imports and hits outside any item.",
                                    "properties": {
                                        "qualified_name": {"type": "string"}, "kind": {"type": "string"},
                                        "start_line": {"type": "integer", "minimum": 1},
                                        "end_line": {"type": "integer", "minimum": 1},
                                        "syntax_error": {"const": true, "description": "The item or an owner header contains a parse error; its qualified identity or range may be wrong. Exact source delivery can still be complete."}
                                    },
                                    "required": ["qualified_name", "kind", "start_line", "end_line"],
                                    "additionalProperties": false
                                }
                            },
                            "required": ["line", "end_line", "start_byte", "end_byte"],
                            "additionalProperties": false
                        }
                    },
                    "hydrated_ranges": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "selector": {"$ref": "#/$defs/selector"},
                                "canonical_range": {"$ref": "#/$defs/range"},
                                "exact_bytes": {"type": "integer", "minimum": 0},
                                "shared": {"type": "boolean", "enum": [true], "description": "The exact bytes are contained in a text or data_base64 canonical_range in an earlier result of this same response. Slice that evidence by byte offset; no further read is needed. Overlapping contexts may be split into byte selectors. This never refers to another response or to a shared reference without bytes."},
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

fn selector_variant(
    kind: &str,
    mut properties: BTreeMap<String, JsonSchema>,
    required: Vec<&str>,
) -> JsonSchema {
    properties.insert(
        "kind".to_string(),
        JsonSchema::string_enum(vec![serde_json::Value::String(kind.to_string())], None),
    );
    let mut required = required.into_iter().map(str::to_string).collect::<Vec<_>>();
    required.push("kind".to_string());
    JsonSchema::object(properties, Some(required), Some(false.into()))
}

fn bounded_integer(minimum: u64, maximum: u64, description: String) -> JsonSchema {
    // Code-mode calls pass through JavaScript numbers, whose exact integer range ends at 2^53 - 1.
    JsonSchema {
        minimum: Some(Number::from(minimum)),
        maximum: Some(Number::from(maximum.min((1_u64 << 53) - 1))),
        ..JsonSchema::integer(Some(description))
    }
}

fn bounded_array(items: JsonSchema, minimum: u64, maximum: u64, description: String) -> JsonSchema {
    JsonSchema {
        min_items: Some(minimum),
        max_items: Some(maximum),
        ..JsonSchema::array(items, Some(description))
    }
}

