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
    "- `await select_output(artifact_id)` reads what was cut from a truncated cell or a command; a finished command's receipt works as well. ",
    "For known lines or matches use `await select_output({artifact_id, selectors})`. ",
    "Both follow exact byte remainders. ",
    "The text is in initial.results, then pages[].results. ",
    "A search can have further matches: check its result's value.search_exhausted. ",
    "More: `/workflows/retained_output`.",
);

pub(super) fn retained_output() -> serde_json::Value {
    serde_json::json!({
        "helpers": ["select_output"],
        "nested_results": "For a notice with nested_result_directory the result also has nested_results; for an intact directory object or its JSON text it has nothing else: historical rows in original order; compact read_rows expand, object rows retain their fields. Pass a row's whole outcome to select_output for its text; pending or incomplete custody is not completion. Never replay producers.",
        "select_output": concat!(
            "await select_output({artifact_id, selectors, source_thread_id?, max_bytes?}) selects only the requested rows in the same cell. ",
            "It follows only exact resumable byte remainders, not producers or arbitrary next actions. ",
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
            "An oversized cell reports result_retained:true and outcome.recovery."
        ),
        "native": {"read_tool_output": ["arguments", "structured", "selection_receipt"]},
        "boundary": "Use the original retained artifact and intended selectors, not a producer replay. Recover exact resumable pages only; preserve source identity and failures."
    })
}
