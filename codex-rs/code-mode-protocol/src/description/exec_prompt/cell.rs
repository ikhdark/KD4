//! Cell execution, completion, and state.

pub(super) const LANGUAGE: &str = r#"Run raw JavaScript as an ES module, not JSON/Markdown. Top-level await works; a top-level return ends the cell and prints a returned value. No browser/Node globals or filesystem/network."#;

pub(super) const FIRST_STEPS: &str = r#"Read named paths directly instead of listing them. When discovery is needed, start searches alongside independent named-input reads and metadata in the first cell.
- Batch every known lookup that is ready, including searches, file sections and history needed later in the task. Wait for prerequisites where results can change the scope or next action.
- Construct, preview, apply and review each fully decided edit in one cell, with all coupled changes in the same patch. Run dependent checks only against the final source after successful publication.
- In the cell that acquires evidence, print together the excerpts and fields you expect to need, within the output limit, not the read receipts or whole corpus. Storing a value does not show it to you; return to the model when a result needs judgment or changes the next action, not just to print saved values."#;

pub(super) const DELIVERY: &str = r#"- When a short final answer follows mechanically from complete results, use final_answer(answerString, {name: actual === expected, ...}) as the only output.
It runs require_checks and offers the answer without another model call. After require_checks you can also use final_answer(answerString).
Await all required work first. Ordinary text stays intermediate unless the cell starts with // @exec: {"deliver": true}.
- Before answering, use `require_checks({name: actual === expected, ...})` on the required facts. Run each known check in the cell that obtains its last input.
It checks caller-supplied booleans, not evidence or coverage. Establish result identities and population completeness from authoritative evidence and derive expectations from the contract. Never weaken a check that fails.
- If delivery is refused, follow delivery_refused.category and its evidence; see `/workflows/declared_workflows/delivery`. Print no failure answer in the cell.
- Use a normal final for long reports, genuine blockers or answers needing judgment."#;

pub(super) const SETTLEMENT: &str = r#"- Await every call. Effects made before a failure remain: recover receipts, never replay. Use `Promise.allSettled` for independent calls that can fail. Command and search results and failures already print compactly, so use `text(result)` or `text(results)` instead of unpacking `.output`, `.files` or `.reason` yourself; select fields only to show less, and show full file reads with `show_source`."#;

pub(super) const FAILURES: &str = r#"- A native failure carries `tool_failure` (also on caught exceptions): follow its safe_next_actions, and retry only if retry_safe. Resume live_operations through their handle instead of starting a duplicate. {timeout_ms} overrides a nested call's deadline; expiry does not stop the process."#;

pub(super) const STATE: &str = r#"- JS bindings reset per exec. store(key,value)/load(key) keep JSON values, native results included, across cells: at most 256 keys and 16 MiB. Reuse a key when its value is superseded; listKeys().usage shows what is used and deleteStored(key) frees it. An uncaught quota error rolls back stored keys, not completed tools."#;

/// Shared by the workflow index and the root update_plan closing-steps section.
#[macro_export]
macro_rules! checked_plan_delivery {
    () => {
        concat!(
            "Only a root cell with first line // @exec: {\"deliver\": true} can also resolve a simple checklist's sole original current input automatically. ",
            "To attest final completion, call require_checks on the completed checks before awaiting set_plan_status with completed statuses and omitted or undefined resolveIds; [] explicitly prevents automatic closure. ",
            "Let the helper select the receipt and the host check eligibility; do not infer closure. ",
            "When the root must reconcile pins explicitly, pass every ready verified pin ID. ",
            "Pass [] on that explicit path only if no pin is ready; do not resolve an unverified pin. ",
            "Before answering, inspect unresolved and verification_gap; a gap prevents automatic resolution. ",
            "Resolve actionable gaps; report genuine blockers or uncertainty without closing the affected obligations. ",
            "Inventory and independent evidence gates still apply."
        )
    };
}

/// Accepted-input provenance is not the plan's compare-and-set revision or retirement consent.
#[macro_export]
macro_rules! earlier_plan_pin_provenance {
    () => {
        concat!(
            "For a pin citing earlier accepted input, reconcile later user instructions first. ",
            "Use the exact {input_id, sha256} from request_user_input.scope_input_provenance.scope_change_refs as pin[].source. ",
            "Pass scope_input_provenance.scope_change_reviewed_revision separately in update_plan. ",
            "On a pin rejection with Available input provenance, use those same two fields from its JSON. ",
            "If the reference is omitted, do not invent it. Neither field refreshes stale scope-reduction approval."
        )
    };
}

const PLAN_WORKFLOW: &str = concat!(
    "For a step handoff use await advance_plan_step(prior,completedIndex,nextIndex); otherwise await set_plan_status(prior,[[index,status],...],resolveIds?). ",
    "For resolve-only, use set_plan_status(prior, [], verifiedIds) with nonempty IDs and the current plan receipt. ",
    "For root-only retirement fields, see update_plan section('scope_change'). ",
    earlier_plan_pin_provenance!(),
    " ",
    checked_plan_delivery!(),
);

const PLAN_INVENTORY: &str = concat!(
    "For registration or disposition including validation receipts and root-only worker_evidence/worker_proof, read resolve_tool('update_plan').section('inventory'). ",
    "Keep inventory separate from checklist actions and resolve; use the current expected_revision."
);

const REQUIRE_CHECKS: &str = concat!(
    "require_checks({name:actual===expected,...}) takes a nonempty object with a separately named boolean for each required fact; anything but true throws. ",
    "The helper checks the supplied booleans, not whether they cover the contract or use complete evidence for the intended population. ",
    "Derive expectations from the contract or authoritative inputs, not guessed counts or formatting. ",
    "The error names each failed check with what it received: undefined usually means a misread field. Inspect it against retained evidence; do not weaken the criteria or replay completed work. ",
    "For checked plan delivery see plan."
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
        "helpers": ["run_graph", "run_graph.each", "run_graph.frontier", "advance_plan_step",
            "set_plan_status", "require_checks"],
        "native": {"update_plan": ["inventory", "measurements", "report_blocked", "scope_change"]},
        "inventory": PLAN_INVENTORY,
        "run_graph": "await run_graph(nodes,{concurrency:4,targets?}) runs 1–256 nodes with concurrency 1–16. Each {id,deps?,run,accept?,requires?,resources?,estimated_ms?,step_id?} has a unique nonblank string id and optional array of dependency IDs. run({depId:value,...}) receives fulfilled values, not result wrappers. Example: [{id:'read',run:()=>tools.read_file({path}),accept:r=>r.file_complete===true},{id:'report',deps:['read'],run:({read})=>read.source_sha256}]. A custom accept(value) replaces the default, must return true (may be async) and must preserve all required success, identity and coverage checks. The default rejects recognized failed or unsettled receipts, failed nested settled batches and pending or failed graph outcomes, not arbitrary domain errors.",
        "scheduling": "Validate the full graph before work. Nonempty targets select only those IDs and their prerequisites. requires lists admitted tool names checked for that closure before dispatch, not permissions. resources:{read:[keys],write:[keys]} prevents conflicting graph-local overlap on shared string keys; not filesystem locks. estimated_ms affects priority only. Results keyed by ID include input_index, optional step_id and status/value. On node failure independent work settles, dependents are skipped, and error.results retains rows including reason and blocked_by where applicable. No retry or rollback.",
        "each": "await run_graph.each(items,(item,index)=>value,{concurrency}) returns settled rows in input order (1–256 items); inspect every status. Unlike run_graph, individual node failures do not reject the batch.",
        "frontier": "await run_graph.frontier(steps,decisions,{concurrency}) adds up to 32 decision leaves within the same 256-node limit. Each {id,reason,deps?,collect} depends only on step IDs. collect(inputs) returns evidence to request a decision or null to omit it, never undefined. Returns {state:'decision_required'|'settled',decisions:[{id,reason,evidence}],results}. Collection is not acceptance; inspect evidence. Graph failures reject with results including decision_reason on fulfilled decision leaves.",
        "delivery": DELIVERY_WORKFLOW,
        "require_checks": REQUIRE_CHECKS,
        "boundary": "Declare dependencies, custom observation predicates and decision frontiers. Reports and successful calls alone do not satisfy the requested outcome."
    })
}

const PERSIST: &str = concat!(
    "Eligible sessions automatically persist committed JSON values and restore them before execution after restart. ",
    "Live JS closures and processes are not stored. Check notices and listKeys() before relying on restored state. ",
    "Legacy persist:false skips activation for that cell, not writes to an already active snapshot; persist:true requires host support.",
);
const STATE_BOUNDARY: &str = concat!(
    "Store compact exact identities, not replay instructions. ",
    "See persist for durability and restart.",
);

pub(super) fn cell_state() -> serde_json::Value {
    serde_json::json!({
        "helpers": ["store", "load", "listKeys", "deleteStored", "notify", "image", "setTimeout", "clearTimeout", "yield_control"],
        "return": "A top-level return runs the cell as the body of an async function: it ends the cell, and a returned value other than undefined is printed. Static export does not compile in such a cell.",
        "storage": concat!(
            "store(key,value) and load(key) keep JSON-serializable values, native results included. A session holds up to 256 keys and 16 MiB, saved drafts included. ",
            "Retain parsed inputs that fit so later edits, checks and new questions can reuse them with load; for large inputs store compact source-bound indexes and recovery handles, not full output objects or only the loader script. ",
            "Keep related fields in one value, overwrite a key when its value is superseded and retire stale copies with deleteStored(key). ",
            "listKeys({after?,limit?}) returns .keys, aligned .entry_bytes, .next_after (pass it as after; null ends) and .usage. ",
            "An uncaught quota error rolls back staged keys, not completed tools. ",
            "On bulk failure, read_rows describes compact array entries in nested_result_recovery_directory; object entries keep their original shape."
        ),
        "integers": "Native JSON results hold integers outside JavaScript's safe range as BigInt, which does not mix with Number in arithmetic. JSON.stringify writes their exact digits (not with a property-list replacer); JSON.parse of that text rounds them. text(result) shows them as {\"$bigint\":\"...\"}.",
        "persist": PERSIST,
        "settlement": concat!(
            "Outstanding unawaited calls cause a cell error and cancellation, not rollback, and an uncaught rejection ends the cell. ",
            "Earlier effects survive failure; recover receipts, never replay them. ",
            "Prefer read_files for independent file reads and Promise.allSettled, not Promise.all, for other independent fallible calls. ",
            "Run builds and other commands that may write outside such batches; admission may serialize them on a resource or the workspace."
        ),
        "failures": concat!(
            "tool_failure (also on caught exceptions) has code, execution_state, effects, retry_safe, safe_next_actions and live_operations. ",
            "A settled failure with no effects or live operations needs only its stated correction or disposition, not external recovery. ",
            "execution_state:not_started means execution did not start; dispatch_state:not_admitted rules out dispatch of the requested action, not housekeeping effects or other work. Neither grants retry permission. ",
            "Resume live work through its owner-issued handle. After an expired {timeout_ms}, check error.results?.completed?.value for a late receipt before recovery; do not replay its effects."
        ),
        "wait": concat!(
            "exec buffers output while an awaited continuation runs, and returns a live cell for example after yield_control() or an input interruption. ",
            "The separate wait tool buffers output until an explicit yield, input activity, final completion or termination, or 10 minutes without output, nested-call completion or notification completion. ",
            "An idle handoff leaves the cell running; inspect before waiting again. ",
            "New user steering, internal completions and agent messages with trigger_turn: true end a wait without terminating a valid cell. ",
            "A pending explicit yield may precede a finished cell's retained terminal result: follow the live cell ID until wait returns the terminal result and closes it."
        ),
        "boundary": STATE_BOUNDARY
    })
}
