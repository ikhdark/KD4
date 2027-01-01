//! Cell execution, completion, and state.

pub(super) const LANGUAGE: &str = r#"Run raw JavaScript as an ES module, not JSON/Markdown. Top-level await works; a top-level return ends the cell and prints a returned value. No filesystem or network, and no browser/Node globals except TextEncoder/TextDecoder."#;

pub(super) const FIRST_STEPS: &str = r#"Read named paths directly instead of listing them. When discovery is needed, start searches alongside independent named-input reads and metadata in the first cell.
- Batch every known lookup that is ready, including searches, file sections and history needed later in the task. Wait for prerequisites where results can change the scope or next action.
- Build, apply and review each fully decided edit in one cell, with all coupled changes in the same patch. Run dependent checks only against the final source after successful publication.
- In the cell that acquires evidence, print together the excerpts and fields you expect to need, within the output limit, not the read receipts or whole corpus. Storing a value does not show it to you; return to the model when a result needs judgment or changes the next action, not just to print saved values."#;

pub(super) const DELIVERY: &str = r#"- When a short final answer follows mechanically from complete results, use final_answer(answerString, {name: actual === expected, ...}) as the only output.
It runs require_checks and offers the answer without another model call. After require_checks you can also use final_answer(answerString).
Await all required work first. Ordinary text stays intermediate unless the cell starts with // @exec: {"deliver": true}.
- Before answering, use `require_checks({name: actual === expected, ...})` on the required facts. Run each known check in the cell that obtains its last input.
It checks caller-supplied booleans, not evidence or coverage. Establish result identities and population completeness from authoritative evidence and derive expectations from the contract. Never weaken a check that fails.
- If delivery is refused, follow delivery_refused.category and its evidence; see `/workflows/declared_workflows/delivery`. Print no failure answer in the cell.
- Use a normal final for long reports, genuine blockers or answers needing judgment."#;

pub(super) const SETTLEMENT: &str = r#"- Await a call to use its result; the cell ends only when every started call has settled, also after an error, and then shows what the others returned. Effects made before a failure remain: recover receipts, never replay. Command, search, patch and image results and failures already print compactly, so use `text(result)` or `text(a, b)` instead of unpacking `.output`, `.files` or `.reason` yourself; select fields only to show less, and show file text with `show_source`."#;

pub(super) const FAILURES: &str = r#"- A native failure carries `tool_failure` (also on caught exceptions): follow its safe_next_actions, and retry only if retry_safe. Resume live_operations through their handle instead of starting a duplicate. {timeout_ms} overrides a nested call's deadline; expiry does not stop the process."#;

pub(super) const STATE: &str = concat!(
    "- JS bindings reset per exec. ",
    "store(key,value)/load(key) keep JSON values, native results included, across cells: at most 256 keys and 16 MiB. ",
    "They keep functions too: store(\"grep\", async (path, re) => {...}) once, then await load(\"grep\")(path, /x/) in later cells. ",
    "A stored function keeps its own source, not outer variables; pass those or load() them inside. ",
    "Reuse a key when its value is superseded; deleteStored(key) frees a key. ",
    "listKeys() is the array of keys; printed, it also shows their types, sizes and the usage. ",
    "An uncaught quota error rolls back stored keys, not completed tools.",
);

const PLAN_WORKFLOW: &str = concat!(
    "await set_plan_status([[index,status],...],resolveIds?) changes and closes steps of the plan as this turn was last shown it. ",
    "[index,'blocked',reason] reports a step that cannot go on. ",
    "await advance_plan_step(completedIndex,nextIndex) completes one step and starts the next. ",
    "Both return the new result. Passed as the first argument, an update_plan result makes them refuse a plan that has changed since. ",
    "To break a step down or add found work, see update_plan section('breakdown'). ",
    "To drop steps that the user withdrew, see update_plan section('withdrawal').",
);

const PLAN_INVENTORY: &str = "Read resolve_tool('update_plan').section('inventory').";

const REQUIRE_CHECKS: &str = concat!(
    "require_checks({name:actual===expected,...}) takes a nonempty object with a separately named boolean for each required fact; anything but true throws. ",
    "The helper checks the supplied booleans, not whether they cover the contract or use complete evidence for the intended population. ",
    "Derive expectations from the contract or authoritative inputs, not guessed counts or formatting. ",
    "The error names each failed check with what it received: undefined usually means a misread field. Inspect it against retained evidence; do not weaken the criteria or replay completed work."
);

const DELIVERY_WORKFLOW: &str = concat!(
    "final_answer(answerString, checks) runs require_checks and offers its sole output through the same delivery gates without a pragma. ",
    "Use the literal call final_answer(...) in the cell. Explicit deliver:false disables automatic delivery. ",
    "A first line // @exec: {\"deliver\": true} offers the cell's printed text as the final answer without another model call. ",
    "Use it for a short answer mechanically derived from complete results; await every check the answer depends on, including an existing plan. Straightforward solo tasks need no plan. ",
    "Read delivery_refused.category. For cell_running, wait with the returned cell_id until terminal settlement; the same cell can still deliver. ",
    "For partial_output, wait with that ID for settlement, but the cell's delivery intent is cleared; compose a new answer from settled evidence, not the partial answer's tail. ",
    "For evidence_recovery_pending, pass each complete delivery_refused.recovery entry to await select_output(entry), not just its arguments; check selection_complete. ",
    "After those selections are complete, if any entry has more_missing_ranges:true or delivery_refused.omitted_recovery_count is positive, an eligible empty delivery retry asks the owner for the next batch. Use any new recovery entries, not guessed selectors or a replay. ",
    "For output_budget with a kept retained answer and required_tokens, if the answer is still valid and required_tokens <= max_retry_tokens, retry with only // @exec: {\"deliver\": true, \"max_output_tokens\": N}, replacing N with required_tokens. If it exceeds the cap, print a shorter valid replacement or give a normal final. ",
    "For verification_gap or an attached delivery_refused.verification_gap, close the gap where an authorized route exists, or state in the answer what stays unverified and why; evidence recovery alone does not establish verification. ",
    "Failed or unsettled work, truncated output and changed input can also refuse delivery. Settle or reconcile the affected work before answering, without replaying effects. ",
    "Native gates apply automatically, and unresolved plan obligations can still block the turn after cell delivery. ",
    empty_delivery_retry!(),
);

pub(super) fn declared_workflows() -> serde_json::Value {
    serde_json::json!({
        "plan": PLAN_WORKFLOW,
        "helpers": ["advance_plan_step", "set_plan_status", "require_checks", "final_answer"],
        "native": {"update_plan": ["breakdown", "inventory", "withdrawal"]},
        "inventory": PLAN_INVENTORY,
        "delivery": DELIVERY_WORKFLOW,
        "require_checks": REQUIRE_CHECKS,
        "boundary": "Reports and successful calls alone do not satisfy the requested outcome."
    })
}

const PERSIST: &str = concat!(
    "Eligible sessions automatically persist committed JSON values and restore them before execution after restart. ",
    "Live JS closures and processes are not stored. Check notices and listKeys() before relying on restored state. ",
    "No option is needed for this. A first line // @exec: {\"persist\": false} starts no saved snapshot in that cell; one already active is still written.",
);
const STORED_FUNCTIONS: &str = concat!(
    "store(key, fn) keeps the source of an arrow function or function expression and load(key) returns it as a strict function; no string escaping and no eval. ",
    "It can use the cell globals (tools, text, load, read_files, ...) and other stored functions through load(). ",
    "Variables of the cell that stored it are gone: pass them as arguments or store them as values. Methods, classes and bound functions are refused. ",
    "Errors name the function and the position inside it as store:key:line:column. listKeys() entries of type function give its parameters. ",
    "It persists like other values and is called under the permissions of the cell that loads it.",
);
const STATE_BOUNDARY: &str = concat!(
    "Store compact exact identities, not replay instructions. ",
    "See persist for durability and restart.",
);

pub(super) fn cell_state() -> serde_json::Value {
    serde_json::json!({
        "helpers": ["store", "load", "listKeys", "deleteStored", "yield_control"],
        "text": "text(...values) prints every argument. An image result of a tool, an MCP result with image blocks or a data URI object {image_url, detail?} prints as an image. A plan result that the script does not print or inspect prints itself at the end of the cell.",
        "return": "A top-level return runs the cell as the body of an async function: it ends the cell, and a returned value other than undefined is printed. Static export does not compile in such a cell.",
        "storage": concat!(
            "store(key,value) and load(key) keep JSON-serializable values, native results included. A session holds up to 256 keys and 16 MiB. Drafts that KD4 keeps of refused plans and failed cells give way first. ",
            "Retain parsed inputs that fit so later edits, checks and new questions can reuse them with load; for large inputs store compact source-bound indexes and recovery handles, not full output objects or only the loader script. ",
            "Keep related fields in one value, overwrite a key when its value is superseded and retire stale copies with deleteStored(key). ",
            "listKeys() is an array of all keys with aligned .entry_bytes and .entries and with .usage. Like load, it reflects this cell's replacements, additions and deletions. ",
            "Each entry has JSON type, state (committed or staged), producer_cell (null for staged or unknown) and sources (up to four retained read references, not proof of freshness or coverage). ",
            "A host restart can lose producer IDs: rely on them only within one host lifetime. ",
            "An uncaught quota error rolls back staged keys, not completed tools. ",
            "On bulk failure, read_rows describes compact array entries in nested_result_recovery_directory; object entries keep their original shape."
        ),
        "functions": STORED_FUNCTIONS,
        "integers": "Native JSON results hold integers outside JavaScript's safe range as BigInt, which does not mix with Number in arithmetic. JSON.stringify writes their exact digits (not with a property-list replacer); JSON.parse of that text rounds them. text(result) shows them as {\"$bigint\":\"...\"}.",
        "persist": PERSIST,
        "settlement": concat!(
            "The cell waits for calls that the script did not await. After an uncaught rejection no further call starts, those already started get up to 15 seconds to settle, and the results appear under the error. ",
            "At most 128 calls run at once; further ones wait for a free place. ",
            "Earlier effects survive failure; recover receipts, never replay them. ",
            "Commands can run at the same time; start one only after another when it reads or writes what the other writes."
        ),
        "failures": concat!(
            "tool_failure (also on caught exceptions) has code, execution_state, effects, retry_safe, safe_next_actions and live_operations. ",
            "A settled failure with no effects or live operations needs only its stated correction or disposition, not external recovery. ",
            "execution_state:not_started means execution did not start; dispatch_state:not_admitted rules out dispatch of the requested action, not housekeeping effects or other work. Neither grants retry permission. ",
            "Resume live work through its owner-issued handle. After an expired {timeout_ms}, check error.results?.completed?.value for a late receipt before recovery; do not replay its effects."
        ),
        "wait": concat!(
            "exec buffers output while an awaited continuation runs, and returns a live cell for example after yield_control() or an input interruption. ",
            "The separate wait tool buffers output until an explicit yield, input activity, final completion or termination, or 10 minutes without output or nested-call completion. ",
            "An idle handoff leaves the cell running; inspect before waiting again. ",
            "New user steering, internal completions and agent messages with trigger_turn: true end a wait without terminating a valid cell. ",
            "A pending explicit yield may precede a finished cell's retained terminal result: follow the live cell ID until wait returns the terminal result and closes it."
        ),
        "boundary": STATE_BOUNDARY
    })
}
