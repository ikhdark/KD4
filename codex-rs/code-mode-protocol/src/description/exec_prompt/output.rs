//! Output limits, retained evidence, and projections.

pub(super) const LIMITS: &str = r#"- Output defaults to 10000 tokens; first-line // @exec: {"max_output_tokens": 40000} raises it (public cap 40000; configured limits may be lower). Request artifact_only_on_success:true only to receive a retained receipt instead of consuming inline streams. For a settled command's complete, hashed retained log, use `r.output_reference.artifact_id` and `select_output({artifact_id,selectors})` in the same cell for known lines or matches. For readable partial or unhashed logs use native `read_tool_output` without inferring complete capture. For a single command-log line or byte window, `select_output` follows exact continuation pages in the same cell. Use recovered `command_log_text` when present (otherwise use the exact native pages); this is combined log text, not separate stdout. Use `r.recovery.arguments` when present for advertised ranges (a preview or fallback may overlap prior output or omit other gaps); take only what the task needs and never rerun the producer. An oversized cell reports result_retained:true and outcome.recovery. For bulk JSON/metrics, print selected fields; never stringify an entire corpus to count or slice it."#;

pub(super) const RECOVERY: &str = r#"- `await select_output({artifact_id, selectors, source_thread_id?, max_bytes?}, options?)`: select and consume retained output in the same cell. For a drained complete command with a matching recovery recipe, `await select_output(receipt)` selects the advertised ranges only.
Returns complete native selections directly; routes eligible authenticated snapshot byte remainders through `recover_output`. Missing or mismatched identity stops the operation. Results remain in `initial.results` and `pages[].results`; for ordered line windows from one authenticated artifact, pass `{preserve_line_windows:true, expected_sha256, expected_bytes}` as the second argument with canonical hash and size.
For a single command-log search, combine initial.results[0].value.hydrated_ranges with exact missing context in pages[].results by canonical byte range. Match pagination is separate: check search_exhausted and the search continuation.
- `await recover_output(initial, {max_calls?, max_bytes?})`: explicitly finish an already-retained native snapshot byte-selection receipt; returns {initial,pages,selection_complete}. Preserves the earlier acquisition checkpoint; follows only exact budget/page-limit remainders, never producers or arbitrary next actions. Defaults: 64 follow-up reads and 8 MiB of serialized receipts, including the initial receipt. Failures retain `.evidence`; no replay or permission grant."#;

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
        "recover_output": "await recover_output(initial, {max_calls?, max_bytes?}) finishes an already retained native snapshot byte-selection receipt and returns {initial,pages,selection_complete}. It keeps the earlier acquisition checkpoint and follows only exact budget or page-limit remainders, never producers or arbitrary next actions. Defaults: 64 follow-up reads and 8 MiB of serialized receipts, including the initial receipt. Failures retain .evidence; no replay or permission grant.",
        "native": {"read_tool_output": ["arguments", "structured", "selection_receipt"]},
        "save_selected_text": "await save_selected_text(selection, path, index) (default index 0) saves one complete UTF-8 lines or bytes result (up to 1 MiB) from an unmodified native read_tool_output receipt with a complete retained artifact. Creates a new file and verifies exact bytes with revision-guarded raw readback. Returns {patch,source,readback} without rereading the artifact. On failure keep error.evidence; never replay an uncertain or committed write.",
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
