//! The advertised contract of read_tool_output.

use codex_tool_artifacts::ArtifactAccess;
use codex_tool_artifacts::RetentionObservation;
use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;
use std::collections::BTreeMap;

mod output;
mod selectors;

pub(crate) use output::read_tool_output_output_schema;

pub(crate) use crate::tools::command_output_artifact::READ_TOOL_OUTPUT_TOOL_NAME;
pub(crate) const READ_TOOL_OUTPUT_MAX_BYTES: usize = 16_384;
pub(crate) use codex_protocol::artifact::script_pages::PAGE_BYTES as READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES;

pub(crate) const SYNTAX_ERROR_HELP: &str = concat!(
    "The item or an owner header contains a parse error; ",
    "its qualified identity or range may be wrong. ",
    "Exact source delivery can still be complete.",
);

macro_rules! search_hydration_help {
    () => {
        concat!(
            "For either reader, search results[].value.hydrated_ranges[] carry text, data_base64 or shared:true. ",
            "A shared range omits the body; ",
            "slice its canonical_range bytes from an earlier result’s covering text (top-level or hydrated) in the same response. ",
        )
    };
}
pub(in super::super) use search_hydration_help;
pub(crate) use selectors::ITEM_LANGUAGES;
pub(crate) use selectors::READ_TOOL_OUTPUT_MAX_SELECTORS;
pub(crate) use selectors::file_selector_schema;
pub(crate) use selectors::selection_batch;
pub(crate) use selectors::tool_output_selector_schema;
pub(in super::super) use selectors::enum_values;
use selectors::bounded_integer;

// Shared literals expand inside concat! so both projections keep their original formatting.
macro_rules! recovery_help {
    (intro) => { "Read a saved tool-output snapshot without rerunning the tool" };
    (search) => { "a complete search page can still have more matches. " };
    (line) => { "A line that cannot fit returns an exact byte continuation " };
    (replay) => { "rerun the producer merely to recover output." };
}

/// Eager prompt projection of the recovery contract; resolve_tool keeps the complete text.
pub(crate) const EAGER_READ_TOOL_OUTPUT_DESCRIPTION: &str = concat!(
    recovery_help!(intro),
    ": `await tools.read_tool_output({artifact_id, selectors:[{kind:\"lines\",start:1978,end:1978},{kind:\"search\",query:\"x\"}]})`, with artifact_id from recovery.arguments, raw_output_artifact_id or output_reference. ",
    "For known records select them directly and batch the selections; ",
    "recovery.arguments, when present, is a bounded recipe, not necessarily all omitted ranges. ",
    "Check omitted_selectors for file snapshots. ",
    "Use complete:true with status:\"ok\" on each results[] row; ",
    "it echoes its selector and holds exact text or data_base64, so a line keeps its terminator (often CRLF on Windows; ",
    "trim it when the line itself is the value), or for search value.hydrated_ranges. ",
    "For either reader, optional value.utf16_slices.in_match_order gives [result index, hydration index (null for top-level text), JS slice start, end] per hit; ",
    recovery_help!(search),
    "Command logs take bytes, lines, tail, search and structured selectors, not section or json_pointer; ",
    "wait for command capture to finalize using the existing live handle. ",
    recovery_help!(line),
    "in this artifact; ",
    "use it rather than read_file. ",
    "For needed gaps, keep successful siblings and continue in-cell: follow command-log row continuations or snapshot remaining_selectors while continuation_stop.resumable holds. ",
    "Report non-resumable gaps; ",
    "page completion need not exhaust a search or structured result. ",
    "Print only needed evidence, and never ",
    recovery_help!(replay),
    " Use `resolve_tool(\"read_tool_output\").section(\"selection_receipt\")` for delivery fields, `section(\"structured\")` for structured selectors, and `section(\"arguments\")` for source_thread_id, audit_only and exact limits.",
);

pub(crate) fn create_read_tool_output_tool() -> ToolSpec {
    let selector_schema = tool_output_selector_schema();
    let artifact_id = JsonSchema::string(Some(
        "Opaque UUID retained by this thread, or by the verified descendant named by source_thread_id.".to_string(),
    ));
    let selectors = selection_batch(
        selector_schema.clone(),
        "Snapshot selections are normalized in canonical order; duplicates and overlapping or adjacent same-kind ranges may merge within limits.".to_string(),
    );

    let flag = |value| JsonSchema {
        enum_values: Some(vec![serde_json::json!(value)]),
        ..JsonSchema::boolean(None)
    };
    // Null has the same effect as omission for the decoder's Option fields.
    let content = JsonSchema::object(BTreeMap::from([("audit_only".into(), flag(false))]), None, None);
    let audit = JsonSchema::object(BTreeMap::from([
        ("audit_only".into(), flag(true)),
        ("selectors".into(), JsonSchema::null(None)),
        ("max_bytes".into(), JsonSchema::null(None)),
        ("cell_recovery".into(), flag(false)),
    ]), Some(vec!["audit_only".into()]), None);

    ToolSpec::Function(ResponsesApiTool {
        name: READ_TOOL_OUTPUT_TOOL_NAME.to_string(),
        description: concat!(
            recovery_help!(intro),
            ". ",
            "Artifacts default to this thread. ",
            "An ancestor may supply source_thread_id to read a verified descendant's retained evidence without waking it; ",
            "peers, ancestors and unrelated threads remain inaccessible. ",
            "Keep source_thread_id on every continuation. ",
            "An ID alone grants no access. ",
            "Batch known searches or selections in one call to share authenticated snapshot validation. ",
            "With neither selectors nor audit_only, read the bounded first line window. ",
            search_hydration_help!(),
            "Check for a search continuation; ",
            recovery_help!(search),
            "Returns exact text or data_base64 for arbitrary bytes up to max_bytes plus continuation metadata; ",
            "a selected line keeps its terminator (often CRLF on Windows), so trim it when the line itself is the value; ",
            "complete indicates requested-selection delivery, not full capture or current workspace freshness. ",
            "Command logs and indexed snapshots share bounded fixed-string/regex search, match coordinates, context and continuations. ",
            "Command-log search is limited to 16 MiB retained bytes (regex verification: 1 MiB); ",
            "larger logs retain streaming bytes, lines, bounded tail and structured extraction. ",
            "tail selects the last lines within a byte cap; ",
            "its exact canonical_range and partial-line metadata permit prefix recovery through child_selectors without automatic prefix reads. ",
            "Command logs do not support section or json_pointer. ",
            "Command capture must finalize before reading; ",
            "resume its live handle first. ",
            recovery_help!(line),
            "for the remaining selection in this same artifact; ",
            "use that continuation rather than read_file, which requires a bounded whole-file text snapshot. ",
            "Source snapshots retain advanced selectors. ",
            "UTF-16 read_file snapshots retain decoded UTF-8 without the BOM: every recovery selector and canonical_sha256/canonical_bytes addresses that decoded snapshot, not original UTF-16 bytes, code units or the original-byte source_sha256. ",
            "Capture gaps and disk failures remain explicitly incomplete. ",
            "A raw command log can still deliver retained bytes when canonical_sha256 is null; ",
            "those bytes do not establish authenticated producer identity. ",
            "Check retained_artifact_complete. ",
            "For command logs follow per-result continuation even on a complete page if more results are needed. ",
            "For snapshots check continuation_stop.reason/resumable; ",
            "remaining_selectors lists the exact unfinished selections across all siblings; ",
            "preserve successful siblings and recover only required missing selections. ",
            "For known records, select their ranges/searches directly; ",
            "an advertised whole-log recovery is not a requirement to read unrelated bytes. ",
            "Recover task-required missing selections in-cell before returning; ",
            "follow their resumable continuations while ranges advance, and report non-resumable failures or gaps instead of looping. ",
            "For a required full 753-line diff with lines 1-24 delivered, recover lines 25-753 from the saved artifact in that same cell. ",
            "Consume pages in-script and print only needed evidence to avoid another enclosing display truncation; ",
            "do not raise default limits or dump huge results. ",
            "Never ",
            recovery_help!(replay),
        ).to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema {
            one_of: Some(vec![content, audit]),
            ..JsonSchema::object(
            BTreeMap::from([
                ("artifact_id".to_string(), artifact_id),
                ("source_thread_id".into(), JsonSchema::string(Some("Optional artifact owner thread UUID. Only this thread or its verified descendants are authorized. No worker wake or permission transfer. Retain this argument on every continuation; foreign evidence does not acquire current-source inspection credit.".into())).allow_null()),
                ("audit_only".to_string(), JsonSchema::boolean(Some(
                    "Audit this handle without content: identity/authenticity, thread ownership/access, logical retained bytes versus unique physical file allocation (shared backing counted once within the thread/store), and known eviction reasons with affected recovery references/selectors. Eviction receipts cover only this process's last 128 evictions; missing reasons and remaining required work are unknown. Physical observations are non-atomic and exclude filesystem metadata/block-level sharing; artifact physical totals are not additive. Use with artifact_id and optional authorized source_thread_id; cannot combine with selectors or delivery controls. No retention lease, acquisition receipt or cross-thread access is created.".into(),
                ))),
                ("selectors".to_string(), selectors.allow_null()),
                ("max_bytes".to_string(), bounded_integer(1, usize::MAX as u64,
                    format!("Maximum delivered source bytes. Direct calls default to and are capped at {READ_TOOL_OUTPUT_MAX_BYTES}. Code-mode scripts default to {READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES} bytes and automatically drain selected snapshot continuations within that source budget, a 1 MiB serialized payload cap, and 64 continuation pages; an explicit smaller limit is preserved. Print only needed evidence. Metadata/escaping can produce a smaller page with a structured resumable stop.")).allow_null()),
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
                "access":{"enum":ArtifactAccess::ALL},
                "reason":{"type":"string"},
                "content_delivered_by_check":{"const":false},
                "content_examined_by_check":{"const":false},
                "identity":{"type":"object","description":"Producer identity and its verification level, not current-source freshness. Command-log origins remain explicitly unverified."},
                "retention":{"type":"object","properties":{
                    "observed":{"enum":RetentionObservation::ALL},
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
