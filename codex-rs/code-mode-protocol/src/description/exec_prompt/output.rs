//! Output limits, retained evidence, and projections.

use crate::DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL;
use crate::MAX_OUTPUT_TOKENS_PER_EXEC_CALL;

pub(super) fn limits() -> String {
    format!(
        "- A cell prints up to {DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL} tokens; first-line // @exec: {{\"max_output_tokens\": {MAX_OUTPUT_TOKENS_PER_EXEC_CALL}}} raises it to at most {MAX_OUTPUT_TOKENS_PER_EXEC_CALL}. \
         Never print a whole corpus or JSON document. \
         Use retained output for the parts you need; never rerun the producer."
    )
}

pub(super) const RECOVERY: &str = concat!(
    "- `await select_output(receipt)` reads the advertised gaps of a finished command or truncated cell (pass the whole notice). ",
    "For known lines or matches use `await select_output({artifact_id, selectors})`. ",
    "Both follow exact byte remainders. ",
    "Read initial.results, then pages[].results. ",
    "A search can have further matches: check its result's value.search_exhausted. ",
    "More: `/workflows/retained_output`.",
);

pub(crate) const RECOVER_OUTPUT: &str = concat!(
    "Already have an authenticated read_tool_output snapshot with only byte selectors? ",
    "Use `await recover_output(initial)` on that receipt instead of selecting again. ",
    "Returns {initial,pages,selection_complete}; follows only exact resumable budget or page-limit remainders, not command logs, producers or arbitrary next actions. ",
    "It stops after 64 follow-up reads or 8 MiB of serialized receipts including initial. ",
    "Keep error.evidence on failure; no replay or permission grant.",
);

pub(super) fn retained_output() -> serde_json::Value {
    serde_json::json!({
        "helpers": ["select_output", "recover_output", "recovery_directory"],
        "recovery_directory": "await recovery_directory(notice) selects nested_result_directory v1 from that cell artifact with select_output limits. Also accepts an intact directory object or its JSON text. Returns historical rows in original order; compact read_rows expand, object rows retain their fields; owner-relative artifact routes inherit the selected directory’s source_thread_id. For retained outcomes use select_output(outcome) to pass its exact route and identity together; pending or incomplete custody is not completion. Never replay producers.",
        "select_output": concat!(
            "await select_output({artifact_id, selectors, source_thread_id?, max_bytes?}) selects only the requested rows in the same cell. ",
            "It follows eligible authenticated byte remainders as in recover_output. ",
            "await select_output(receipt) takes the advertised ranges of a drained complete command with a matching recovery recipe. ",
            "Pass a retained outcome or scoped delivery-recovery recipe with its canonical_sha256 and canonical_bytes; only the named selections are recovered. ",
            "For a truncated cell pass the whole notice, including its continuation, or its compact cell-recovery:start recipe (not just the arguments). ",
            "It finishes each native byte selection before following the next advertised gap. ",
            "Read initial.results and pages[].results in order; directory rows are metadata, not output bytes. ",
            "The 64 follow-up calls and 8 MiB of serialized receipts include directory reads. ",
            "Missing or mismatched identity stops recovery; keep error.evidence."
        ),
        "command_logs": concat!(
            "The artifact_id of a settled command's complete, hashed log is r.output_reference.artifact_id. For readable partial or unhashed logs use native read_tool_output without inferring complete capture. ",
            "For a single line or byte window select_output follows exact continuation pages; use the recovered command_log_text when present, otherwise the native pages. ",
            "The original UUID selects mixed bytes. Append :stdout or :stderr to select just one indexed pipe; all ranges, continuations and hashes then refer to that pipe. Legacy or PTY logs may have only mixed output. ",
            "For a single search combine initial.results[0].value.hydrated_ranges with exact missing context in pages[].results by canonical byte range. Match pagination is separate: check search_exhausted and the search continuation. ",
            "r.recovery.arguments gives advertised ranges; a preview or fallback may overlap prior output or omit other gaps. ",
            "Request artifact_only_on_success:true only to receive a retained receipt instead of consuming inline streams. An oversized cell reports result_retained:true and outcome.recovery."
        ),
        "recover_output": RECOVER_OUTPUT,
        "native": {"read_tool_output": ["arguments", "structured", "selection_receipt"]},
        "boundary": "Use the original retained artifact and intended selectors, not a producer replay. Recover exact resumable pages only; preserve source identity and failures."
    })
}

pub(super) fn projections() -> serde_json::Value {
    serde_json::json!({
        "helpers": ["extract_result", "format_tool_result", "output_projections.packSparseStructuredRows"],
        "extract_result": "extract_result(receipt,{fields:[{name,pointer}],format}) requires the unmodified native result. Select 1–64 unique named RFC 6901 pointers. format: json, or text for one non-null scalar. Returns {text,values,provenance} (1 MiB limit).",
        "format_tool_result": "format_tool_result(enabledToolName,serializableResult) returns display text, including for stored or cloned results; restores no provenance.",
        "packSparseStructuredRows": "output_projections.packSparseStructuredRows(page, fieldPointers) shortens one complete structured page for printing. It returns {page} unchanged or, when that is shorter, {page,fields,dictionaries?}: a row value is then [field index, value, ...], and a value of a field with a dictionary is an index into it.",
        "boundary": "Projections do not replace original receipts or grant coverage."
    })
}
