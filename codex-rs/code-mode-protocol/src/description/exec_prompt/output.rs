//! Output limits, retained evidence, and projections.

use crate::DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL;
use crate::MAX_OUTPUT_TOKENS_PER_EXEC_CALL;

pub(super) fn limits() -> String {
    format!(
        "- A cell prints up to {DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL} tokens; first-line // @exec: {{\"max_output_tokens\": {MAX_OUTPUT_TOKENS_PER_EXEC_CALL}}} raises it to at most {MAX_OUTPUT_TOKENS_PER_EXEC_CALL}. \
         Never print a whole corpus or JSON document. \
         Omitted output is retained: use the receipt's recovery.arguments or `select_output` for the parts you need, and never rerun the producer."
    )
}

pub(super) const RECOVERY: &str = r#"- `await select_output(receipt)` for the omitted ranges of a finished command, or `await select_output({artifact_id, selectors})` for known lines or matches, reads retained output and follows its byte remainders. Read initial.results, then pages[].results. A search can have further matches: check search_exhausted. More: `/workflows/retained_output`."#;

pub(crate) const RECOVER_OUTPUT: &str = concat!(
    "Already have an authenticated read_tool_output snapshot with only byte selectors? ",
    "Use `await recover_output(initial)` on that receipt instead of selecting again. ",
    "Returns {initial,pages,selection_complete}; follows only exact resumable budget or page-limit remainders, not command logs, producers or arbitrary next actions. ",
    "Optional second argument {max_calls,max_bytes} defaults to 64 follow-up reads and 8 MiB of serialized receipts including initial. ",
    "Keep error.evidence on failure; no replay or permission grant.",
);
pub(crate) const SAVE_SELECTED_TEXT: &str = concat!(
    "For an authorized new file, `await save_selected_text(selection,path,index)` takes one complete UTF-8 lines or bytes row (default index 0, up to 1 MiB) from a complete retained artifact. ",
    "Pass the unmodified native read_tool_output receipt containing that row, e.g. result.initial or one of result.pages from select_output, not the wrapper or joined text. ",
    "Returns {patch,source,readback} after revision-guarded raw byte verification without rereading the artifact. ",
    "Keep error.evidence on failure; never replay an uncertain or committed write.",
);

pub(super) fn retained_output() -> serde_json::Value {
    serde_json::json!({
        "helpers": ["select_output", "recover_output", "recovery_directory", "save_selected_text"],
        "recovery_directory": "await recovery_directory(notice) selects nested_result_directory v1 from that cell artifact with select_output limits. Also accepts an intact directory object or its JSON text. Returns historical rows in original order; compact read_rows expand, object rows retain their fields; owner-relative artifact routes inherit the selected directory’s source_thread_id. For retained outcomes use select_output(outcome.recovery.arguments, {expected_sha256:outcome.canonical_sha256,expected_bytes:outcome.canonical_bytes}); pending or incomplete custody is not completion. Never replay producers.",
        "select_output": concat!(
            "await select_output({artifact_id, selectors, source_thread_id?, max_bytes?}, options?) selects and consumes retained output in the same cell; await select_output(receipt) takes only the advertised ranges of a drained complete command with a matching recovery recipe. ",
            "Returns complete native selections directly and routes eligible authenticated snapshot byte remainders through recover_output. Missing or mismatched identity stops the operation. Results stay in initial.results and pages[].results. ",
            "For ordered line windows from one authenticated artifact pass {preserve_line_windows:true, expected_sha256, expected_bytes} as options with the canonical hash and size; read .line_windows."
        ),
        "command_logs": concat!(
            "The artifact_id of a settled command's complete, hashed log is r.output_reference.artifact_id. For readable partial or unhashed logs use native read_tool_output without inferring complete capture. ",
            "For a single line or byte window select_output follows exact continuation pages; use the recovered command_log_text when present, otherwise the native pages. It is combined log text, not separate stdout. ",
            "For a single search combine initial.results[0].value.hydrated_ranges with exact missing context in pages[].results by canonical byte range. Match pagination is separate: check search_exhausted and the search continuation. ",
            "r.recovery.arguments gives advertised ranges; a preview or fallback may overlap prior output or omit other gaps. ",
            "Request artifact_only_on_success:true only to receive a retained receipt instead of consuming inline streams. An oversized cell reports result_retained:true and outcome.recovery."
        ),
        "recover_output": RECOVER_OUTPUT,
        "native": {"read_tool_output": ["arguments", "structured", "selection_receipt"]},
        "save_selected_text": SAVE_SELECTED_TEXT,
        "boundary": "Use the original retained artifact and intended selectors, not a producer replay. Recover exact resumable pages only; preserve source identity and failures."
    })
}

pub(super) fn projections() -> serde_json::Value {
    serde_json::json!({
        "helpers": ["extract_result", "emit_file_report", "format_tool_result"],
        "object": "output_projections",
        "extract_result": "extract_result(receipt,{fields:[{name,pointer}],format,row?}) requires the unmodified native result. Select 1–64 unique named RFC 6901 pointers, optionally relative to one unique row:{pointer,where:[{pointer,value}]} matching all predicates. format: json, text (one field), csv or tsv; non-JSON formats require non-null scalars. Returns {text,values,provenance} (1 MiB limit).",
        "format_tool_result": "format_tool_result(enabledToolName,serializableResult) returns display text, including for stored or cloned results; restores no provenance.",
        "emit_file_report": "await emit_file_report({path,pointer:'',fields:[{name,pointer}],format:'json'}) selects 1–64 named fields. Each field pointer is relative to the optional base JSON pointer (default root). Prints the rendered text and returns provenance. On rendering failure reuse error.evidence with extract_result instead of rereading.",
        "boundary": "Projections do not replace original receipts or grant coverage. In a cell, Object.keys(output_projections) lists available methods."
    })
}

pub(super) fn engineering() -> serde_json::Value {
    serde_json::json!({
        "helpers": ["engineering_diff", "schema_fixture", "minimize_diagnostic"],
        "engineering_diff": "engineering_diff(left,right) compares bounded JSON values and returns changes with pointer path, operation and applicable before/after values. With {names,windows?} as third argument, compare only those string-valued variables, returning {changes,absent_from_both} without values; windows:true folds ASCII name case.",
        "schema_fixture": "schema_fixture(schema,{string:''}) derives a bounded JSON value for simple primitive, const, required object, minItems array and acyclic local pointer schemas. Unsupported constraints reject; not validation or authority to create a workload.",
        "minimize_diagnostic": "Only for authorized repeatable observations: await minimize_diagnostic(groups,probe,{max_runs:64,seconds:30}) calls probe(subset,remainingMs) for a match (true), miss (false) or unknown (null). Returns {status,groups,runs}; incomplete is not a minimality result. Respect task limits; elapsed budget does not interrupt an active probe.",
        "boundary": "Supply explicit resolved values, a bounded schema, or a bounded probe; these helpers do not infer changes or grant authority."
    })
}
