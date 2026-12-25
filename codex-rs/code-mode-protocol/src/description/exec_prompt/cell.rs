//! Cell execution, completion, and state.

pub(super) const LANGUAGE: &str = r#"Run raw JavaScript as an ES module, not JSON/Markdown (escape a regex literal once: /foo\(/, not /foo\\(/); top-level await is supported, top-level return is invalid (use conditional blocks or return inside a function). No browser/Node globals or filesystem/network."#;

pub(super) const FIRST_STEPS: &str = r#"Read named paths directly instead of listing them. When discovery is needed, start searches alongside independent named-input reads and metadata in the first cell.
- For Cargo warning/error log triage with source verification, `await show_cargo_diagnostics("build-*.log", /deprecated|unused/i)` combines discovery, numbered diagnostics and enclosing Rust functions in one call instead of separate listing, log and source reads. Accepts a path or unique cwd-relative glob (including ignored files), optional literal or RegExp; requires inspect_files/list and read_file. Only for authorized in-workspace source reads. Unresolved sites are not proof.
- If matches identify targets unambiguously, read them and check applicable guidance in that cell. Batch independent metadata, bounded reads, known helper lookups and continuations; when whole files are required: const reads = await read_files(["a.rs", "b.rs"], {full:true}); check each row.file_complete before using its contents. Print only the excerpts or fields the next decision needs, not the read receipts or whole corpus. Start required setup alongside independent reads of named inputs. Once an edit is decided, construct, preview as needed, apply and review it in one cell rather than staging or printing drafts across cells. In a fully specified workflow, include guards, prescribed commands, independent saved-file readbacks and completion in that cell; return to the model when interpretation changes the next action. For an already-specified exact replacement, when the read confirms the expected text and supplies its full source hash, use that receipt to submit the guarded replacement in the same cell rather than returning it to the model just to reuse it."#;

pub(super) const DELIVERY: &str = r#"- Finish in the cell that does the work: once the remaining steps are known and the final answer, such as a short status or JSON, can be built from their results, start that cell with // @exec: {"deliver": true}, await the work and any check the answer depends on (including any existing plan; no plan needed for straightforward solo tasks), and print only the answer computed from those results. That text becomes the final answer without another model call, so do not stop just to look at results first. Failed, unsettled or truncated work, pending evidence recovery and changed input can refuse cell delivery and return the cell's output, so you can continue normally: print no failure answer and write no else branch. Native gates apply automatically; unresolved plan obligations can still block the turn after cell delivery.
- If a checklist exists, use set_plan_status(prior,[[index,status],...],verifiedIds) to close verified steps and pins together.
- For planned edits the root supplies {self_review} as the fourth argument, using undefined instead of verifiedIds only for checked completion of a simple checklist with a clean review and a sole current input.
- Inspect unresolved and candidate_review.gap before delivery. A gap prevents automatic input resolution; address it or report the limitation without claiming a clean review.
- obligations is a summary object, not an array; iterate unresolved IDs.
- After exact recovery, use an empty delivery retry only for an eligible retained answer.
- Before closing a plan or printing, call require_checks({name: actual === expected, ...}) with a separately named boolean for each required fact. Derive expectations from the contract or authoritative inputs, not guessed counts or formatting. On failure, inspect the false or non-boolean checks against retained evidence; do not weaken the criteria or replay completed work.
- Use a normal final for long reports or answers needing judgment."#;

pub(super) const SETTLEMENT: &str = r#"- Await every call: outstanding unawaited calls cause a cell error and cancellation, not rollback, and an uncaught rejection ends the cell. Earlier effects survive failure; recover receipts, never replay them. For independent file reads, prefer `read_files` (including per-path selectors). For other independent fallible calls, use `Promise.allSettled`, not fail-fast `Promise.all`, then print the selected values or failure fields, not the whole results array. Run builds and other commands that may write outside such batches; admission may serialize them on a resource or the workspace."#;

pub(super) const FAILURES: &str = r#"- A native failure exposes `tool_failure` (also on caught exceptions): read its `code`, `execution_state`, `effects`, `retry_safe`, `safe_next_actions` and `live_operations`. A settled failure with no effects or live operations needs only its stated correction or disposition, not external recovery. `execution_state:not_started` means execution did not start; `dispatch_state:not_admitted` rules out dispatch of the requested action, not housekeeping effects or other work. Neither grants retry permission; resume live work through its owner-issued handle rather than launching a duplicate. { timeout_ms } overrides a nested call's deadline; expiry does not settle the process. Check `error.results?.completed?.value` for a late receipt before recovery; do not replay its effects."#;

pub(super) const STATE: &str = r#"- JS bindings reset per exec; store(key,value)/load(key) keep JSON-serializable values across cells, native results included. Retain parsed inputs that fit and project later with load; for large inputs store compact source-bound indexes and recovery handles, not full output objects or only the loader script. Integers outside JS's safe range become BigInt, which JSON.stringify rejects; prefer text(result) for native display. A session holds up to 256 keys and 8 MiB of stored values, saved drafts included: keep related fields in one value, overwrite a key when its value is superseded, and use deleteStored to retire stale copies; listKeys() returns .keys, aligned .entry_bytes, .next_after and .usage. An uncaught quota error rolls back staged keys, not completed tools. On bulk failure, read_rows describes compact array entries in nested_result_recovery_directory; object entries keep their original shape. By default this is runtime-local state. First-line // @exec: {"persist":true} requests durable named state for this and subsequent cells, not live functions. To restore after restart request it in the first cell, before storing new values; check notices and listKeys()."#;

pub(super) fn declared_workflows() -> serde_json::Value {
    serde_json::json!({
        "plan": concat!(
            "Use advance_plan_step(prior,completed,next) or set_plan_status(prior,[[index,status],...],resolveIds?,{compact:true,self_review?}). ",
            "For resolve-only, use set_plan_status(prior, [], verifiedIds) with nonempty IDs and the current plan receipt. ",
            "In a deliver cell after require_checks passes, omit resolveIds or pass undefined with a clean self_review to certify the simple checklist and its sole original current input together. ",
            "Supply explicit IDs (or [] to leave pins pending) for other cases; inspect unresolved. Inventory and independent evidence gates still apply."
        ),
        "helpers": ["run_graph", "run_graph.each", "run_graph.frontier", "advance_plan_step",
            "set_plan_status", "require_checks"],
        "native": {"update_plan": ["inventory", "measurements", "report_blocked", "scope_change"]},
        "inventory": "For registration or disposition including validation receipts and worker_evidence/worker_proof, read resolve_tool('update_plan').section('inventory'). Keep inventory separate from checklist actions and resolve; use the current expected_revision.",
        "run_graph": "await run_graph(nodes,{concurrency:4,targets?}) runs 1–256 nodes with concurrency 1–16. Each {id,deps?,run,accept?,requires?,resources?,estimated_ms?,step_id?} has a unique nonblank string id and optional array of dependency IDs. run({depId:value,...}) receives fulfilled values, not result wrappers. Example: [{id:'read',run:()=>tools.read_file({path}),accept:r=>r.file_complete===true},{id:'report',deps:['read'],run:({read})=>read.source_sha256}]. A custom accept(value) replaces the default, must return true (may be async) and must preserve all required success, identity and coverage checks. The default rejects recognized failed or unsettled receipts, failed nested settled batches and pending or failed graph outcomes, not arbitrary domain errors.",
        "scheduling": "Validate the full graph before work. Nonempty targets select only those IDs and their prerequisites. requires lists admitted tool names checked for that closure before dispatch, not permissions. resources:{read:[keys],write:[keys]} prevents conflicting graph-local overlap on shared string keys; not filesystem locks. estimated_ms affects priority only. Results keyed by ID include input_index, optional step_id and status/value. On node failure independent work settles, dependents are skipped, and error.results retains rows including reason and blocked_by where applicable. No retry or rollback.",
        "each": "await run_graph.each(items,(item,index)=>value,{concurrency}) returns settled rows in input order (1–256 items); inspect every status. Unlike run_graph, individual node failures do not reject the batch.",
        "frontier": "await run_graph.frontier(steps,decisions,{concurrency}) adds up to 32 decision leaves within the same 256-node limit. Each {id,reason,deps?,collect} depends only on step IDs. collect(inputs) returns evidence to request a decision or null to omit it, never undefined. Returns {state:'decision_required'|'settled',decisions:[{id,reason,evidence}],results}. Collection is not acceptance; inspect evidence. Graph failures reject with results including decision_reason on fulfilled decision leaves.",
        "delivery": concat!(
            "A first line // @exec: {\"deliver\": true} offers the cell's printed text as the final answer without another model call. ",
            "Await every check the answer depends on, including an existing plan; straightforward solo tasks need no plan. ",
            "Failed, unsettled or truncated work, pending evidence recovery and changed input refuse delivery and return the cell's output instead. ",
            "Native gates apply automatically, and unresolved plan obligations can still block the turn after cell delivery. ",
            "After exact recovery, use an empty delivery retry only for an eligible retained answer."
        ),
        "require_checks": "require_checks({name:actual===expected,...}) takes a nonempty object with a separately named boolean for each required fact; anything but true throws. Derive expectations from the contract or authoritative inputs, not guessed counts or formatting. The error's evidence.failed lists {name,outcome:'false'|'non_boolean'}: inspect those against retained evidence; do not weaken the criteria or replay completed work. A pass also lets a following set_plan_status in the same cell certify the checklist.",
        "boundary": "Declare dependencies, custom observation predicates and decision frontiers. Reports and successful calls alone do not satisfy the requested outcome."
    })
}

pub(super) fn cell_state() -> serde_json::Value {
    serde_json::json!({
        "helpers": ["store", "load", "listKeys", "deleteStored", "notify", "image", "setTimeout", "clearTimeout", "yield_control"],
        "return": "A top-level return runs the cell as the body of an async function: it ends the cell, and a returned value other than undefined is printed. Static export does not compile in such a cell.",
        "storage": concat!(
            "store(key,value) and load(key) keep JSON-serializable values, native results included. A session holds up to 256 keys and 8 MiB, saved drafts included. ",
            "Retain parsed inputs that fit and project later with load; for large inputs store compact source-bound indexes and recovery handles, not full output objects or only the loader script. ",
            "Keep related fields in one value, overwrite a key when its value is superseded and retire stale copies with deleteStored(key). ",
            "listKeys({after?,limit?}) returns .keys, aligned .entry_bytes, .next_after (pass it as after; null ends) and .usage. ",
            "An uncaught quota error rolls back staged keys, not completed tools. ",
            "On bulk failure, read_rows describes compact array entries in nested_result_recovery_directory; object entries keep their original shape."
        ),
        "integers": "Native JSON results hold integers outside JavaScript's safe range as BigInt, which does not mix with Number in arithmetic. JSON.stringify writes their exact digits (not with a property-list replacer); JSON.parse of that text rounds them. text(result) shows them as {\"$bigint\":\"...\"}.",
        "persist": "By default stored values are runtime-local. First-line // @exec: {\"persist\":true} requests durable named state for this and subsequent cells, not live functions. To restore after restart request it in the first cell, before storing new values; check notices and listKeys().",
        "settlement": concat!(
            "Outstanding unawaited calls cause a cell error and cancellation, not rollback, and an uncaught rejection ends the cell. ",
            "Earlier effects survive failure; recover receipts, never replay them. ",
            "Prefer read_files for independent file reads and Promise.allSettled, not Promise.all, for other independent fallible calls; print the selected values or failure fields, not the whole results array. ",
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
        "boundary": "Store compact exact identities, not replay instructions. State is runtime-local by default; the persist pragma requests session durability for this and subsequent cells (committed JSON values, not live JS closures)."
    })
}
