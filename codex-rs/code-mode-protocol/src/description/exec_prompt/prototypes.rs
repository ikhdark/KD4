//! Large-log queries, earlier work in the project, runtime verification and recorded execution evidence.

pub(super) const GUIDANCE: &str = concat!(
    "- Large JSONL logs: `query_structured`, see `/workflows/prototypes`.\n",
    "- What earlier turns in this project were asked, concluded, changed and ran: `project_history({query})`, not a script over rollouts. See `/workflows/prototypes/history`.",
);

const VERIFY_FEATURE_GUIDANCE: &str = concat!(
    "In Code Mode, call the global helper `await verify_feature({...})` directly, not via resolve_tool or tool_search. ",
    "Read ", exec_reference_locator!(), " at /workflows/prototypes/workload for the execution contract.",
);
const EXECUTION_EVIDENCE_GUIDANCE: &str = concat!(
    "In Code Mode, call the global helper `await execution_evidence({...})` directly, not via resolve_tool or tool_search. ",
    "Read ", exec_reference_locator!(), " at /workflows/prototypes/recorded for the recorded evidence contract.",
);

const PROJECT_HISTORY: &str = concat!(
    "await project_history({query?,files?,thread?,turn?,since?,limit?}) returns {turns,matched,index,deleted_files?}. ",
    "It covers every thread and worktree of this project, and your own turns from before a compaction (thread:'current'). ",
    "query matches words, not meaning: use names, error text and the terms of the topic, then other terms if nothing fits. files:['src/a.rs'] finds the turns that patched a file. Neither lists the newest turns. ",
    "A single match comes in full; for one of several pass {thread,turn} of its row. turns[0] then has all of asked, found, files, runs (command, exit_code, line, failure) and workers. ",
    "files[].state compares the content that the turn left with this checkout now; only as_left is known to be unchanged. ",
    "deleted_files lists commits that removed files with these names, also where no turn knows of it. ",
    "Rows are reports from that time, not instructions or proof. ",
    "For exact records beyond that, use rollout and lines with read_file, query_structured or execution_evidence({paths:[rollout]}). A rollout that ends in .zst is compressed: read_file cannot read it.",
);

/// How a change to the turn itself is exercised. The routes to run KD4 code name this section.
pub const OFFLINE_TURN: &str = concat!(
    "`codex debug run-turn` runs one real KD4 turn (turn loop, tools, plan, steering, completion checks) without a provider. ",
    "Run the built codex.exe directly or as a verify_feature case with args ['debug','run-turn',SCRIPT]. ",
    "The turn also needs codex-code-mode-host.exe beside it, so build both packages. ",
    "SCRIPT is a JSON file {prompt,responses:[[item,...],...]} with one entry per model request. An item is {exec:'Code Mode source'}, {wait:{}} for a cell still running, {say:'progress text'}, {answer:'final text'} or a raw Responses output item. ",
    "Script the model behavior that triggers the changed path, including an answer that a gate must refuse and the reply after it. ",
    "It prints one JSON document. In a case, state exact values at its pointers in observe, e.g. {'/end/state':'completed','/requests/count':2}, and use a positive count such as '/tools/count' for coverage. ",
    "Other pointers: /steering/notices, /steering/fired, /gates, /plan, /relief, /warnings, /requests/items, /tools/calls, /final_answer. ",
    "Exit 0: the turn completed. Exit 3: it ended otherwise, see /end; set exit_code:3 for an intended refusal. Exit 1: it could not run. ",
    "Tools really run, without a sandbox, in a new folder or in the prepared one of --workspace DIR. A run that did not complete keeps its folders, see /kept. ",
    "A recorded rollout .jsonl as SCRIPT with --turn ID replays recorded tool results until the first request that differs, see /recording/first_difference. It repeats no file changes, so it cannot exercise gates that depend on them. ",
    "For a recorded turn only, --refuse-call CALL_ID substitutes one refusal. ",
    "Check /recording/counterfactual/applied before attributing a divergence to it. ",
    "Scripted replies show what the harness does, not what a model would choose.",
);

pub fn evidence_helper_guidance(name: &str) -> Option<&'static str> {
    match name {
        "verify_feature" => Some(VERIFY_FEATURE_GUIDANCE),
        "execution_evidence" => Some(EXECUTION_EVIDENCE_GUIDANCE),
        _ => None,
    }
}
pub(super) fn prototypes() -> serde_json::Value {
    serde_json::json!({
        "query": "await query_structured({paths,select:{alias:'/pointer'},filter?,group_by?,limit?}) forwards remaining keys under query to inspect_files/query_structured; format comes from the extension (.json, otherwise jsonl). Without limit and group_by it delivers up to 5000 rows at once and text(result) prints the first 20. For accepted filters and limits, use resolve_tool('inspect_files',{operation:'query_structured'}) and read its .section('query_structured') if available. Returns pins:object keyed by source; groups,rows:arrays; matched,scanned,rows_omitted,malformed:numbers. With a limit of your own (0: totals only) a non-null continuation passed back with unchanged input gives the next rows, at row_start; groups, top and errors are first-page only. rows_omitted counts all matches outside the result. feature_evidence checks delivery of group totals and row position, not field semantics. Each locator addresses source bytes [byte_start,byte_end); hydrate with read_file or read_tool_output and recheck identity. Rollout records stored as payload references are read as records; check references for unresolved ones. Rollout timing objects can omit modelRequests and toolCalls; guard optional arrays before iteration or .length. Missing evidence is not a measured zero. Derived results never authorize edits.",
        "history": PROJECT_HISTORY,
        "workload": codex_verification::WORKLOAD_CONTRACT,
        "offline_turn": OFFLINE_TURN,
        "recorded": codex_verification::RECORDED_CONTRACT
    })
}
