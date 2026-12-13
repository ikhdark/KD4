const LAZY_NESTED_TOOL_SCHEMA_GUIDANCE: &str = r#"Stable built-in contracts may follow; external and omitted contracts remain lazy. Omission is not deactivation: resolve known exact names locally; calls still pass current authorization."#;
/// The compatibility locator indexes executable helpers and native contracts.
pub const EXEC_REFERENCE_LOCATOR: &str = "context:exec-reference";

pub fn exec_helper_index() -> String {
    static INDEX: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    INDEX.get_or_init(build_exec_helper_index).clone()
}

fn build_exec_helper_index() -> String {
    let index = serde_json::json!({
        "kind": "exec_helper_index",
        "schema_version": 1,
        "availability": "Helpers use the cell's currently admitted tools. This index grants no permission.",
        "tool_discovery": "Resolve the advertised group name and pass {operation, arguments} to the callable. Use its .description or .section(name) for the current native contract.",
        "workflows": {
            "retained_output": {
                "helpers": ["select_output", "recover_output", "save_selected_text"],
                "native": {"read_tool_output": ["arguments", "structured", "selection_receipt"]},
                "boundary": "Use the original retained artifact and intended selectors, not a producer replay. Recover exact resumable pages only; preserve source identity and failures."
            },
            "source_evidence": {
                "helpers": ["read_files", "full_read_text", "full_read_bytes", "read_edit_evidence",
                    "read_context", "search_context", "restore_context", "pack_context_rows",
                    "search_files", "retrieve_source"],
                "native": {"read_file": ["raw_byte_ranges", "structured", "json_pointer"],
                    "inspect_files": ["search", "read_history"]},
                "structural_reads": "Use read_files(paths,{outline:true}) or read_files(paths,{symbols:{[path]:[names...]}}) for supported source files. These are mutually exclusive with full, line_ranges and selectors_by_path. Supply every path, 64 symbol names total. Inspect each native selection and its completeness.",
                "context_read": "read_context(path, {selectors?, preview_lines?, detail?, previous?}) reads the selected ranges, the requested preview, or otherwise the complete file. Keep the last acquisition for content; an unchanged result can be passed as previous for the same query even after store/load, but supplies no new coverage. Use detail:defer instead to retain only a snapshot locator; restore_context selects from that authenticated snapshot without reopening the file.",
                "context_search": "search_context hydrates results for source inspection but skips hydration for count_only; owner and consumer priorities apply only to hydrated results.",
                "boundary": "Coverage, current revision, and exact-byte identity are separate. For a repeated guard use the full hash of the matching representation; authenticate retained snapshots, not live raw prefixes."
            },
            "file_workflows": {
                "helpers": ["guarded_line", "apply_literal_edits", "apply_patch_plan", "review_patch", "diff_turn_changes", "verify_paths_absent",
                    "verify_file_bytes", "read_verified_prefix", "create_verified_text",
                    "create_verified_texts", "verify_published_bytes", "replace_with_compensation",
                    "ensure_json_value"],
                "native": {"apply_patch": ["arguments"]},
                "apply_literal_edits": "await apply_literal_edits(from, to, [{path, source_sha256?, count?}]). For exact literal edits in generated or minified files, omit source_sha256 to stream an original-byte SHA-256 with inspect_files/checksum; keep an existing required hash when the edit depends on that revision. The helper runs one native count- and hash-guarded patch and independently verifies final digests for all targets, including no-ops, without a text snapshot. On refusal or unverified readback, do not retry.",
                "diff_turn_changes": "await diff_turn_changes(paths?) reads context:turn-diff for this turn's tracked patch history only. Requires a selected environment with full read access. Omit paths for all; use exact workspace-relative names, including either side of a move. Each file has path (= after), before, after and diff. Missing paths (unmatched), skipped files beyond 128 (omitted) or bodies beyond 32768 UTF-16 units (omitted_bodies, marked diff_omitted:true) leave complete:false. Read result.all_files in-cell for all matched bodies, even oversized ones. It, omitted diff properties and the full historical snapshot row (full_read_text) are non-enumerable, so save needed bodies separately before storing. Partial, mixed-environment and oversized snapshots are refused. Not live verification or command effects; check current endpoints separately.",
                "apply_patch_plan_replace": "Use replace:[[path,source_sha256,from,to,count?], ...] with the full original hash for revision-dependent edits. Only for exact literals independent of a prior revision, replace:[{path,from,to,count?}] acquires fresh native checksums before publication. Use update:[[path,source_sha256,start,end,lines], ...] for known inclusive line ranges in source order with newline-free strings. Interleaved edits to the same path and revision form one update in first-seen order. Use one spelling per file; do not mix ranges and literals on one file. Changed guards start new hunks; literals require one original revision. Omitted or malformed tuple guards are not inferred. On an exact no-effect failure, load(result.draft_key) if returned, reconcile only rejected tuples against their guards and explicitly submit corrected work. draft_error means retention failed. Local pre-tool failures can identify a bounded edit_source key in the script error. Never auto-replay. Reject missing markers or empty extractions; verify the recovered files, edit counts and content before retiring the original with deleteStored(key).",
                "apply_patch_plan_remove": "For authorized file removals, include remove: [[path, source_sha256], ...] in the same apply_patch_plan call. Each removal contributes a full-hash guard before all edits and a native delete hunk; it uses two of the 64 rows. Do not repeat the same removal guard in guard.",
                "review_patch": {
                    "signature": "const review = await review_patch(patch, before); text(review)",
                    "inputs": "Read-only after await apply_patch_plan(plan) or tools.apply_patch. Pass its unmodified native result and the original read_files(paths,{full:true}) rows (including rows saved with store/load) for updates. Use those source_sha256 guards in the plan. No before row for a create. Up to 32 distinct committed UTF-8 adds/updates, one publication per endpoint. No moves or deletes.",
                    "result": "Reads the actual committed paths once, checks the original and current bytes against native endpoint and write identities, and shows paired native hunks including context. One-based start and count; count zero denotes an insertion point. Unchanged paths have no readback. complete means every changed section is included, not semantic approval. Truncated headers or limits (128 sections and 32768 UTF-16 text units total) leave complete:false; inspect remaining changes using before and review.readbacks, the non-enumerable full read_files rows in files order. Save those rows explicitly for reuse; no store keys are changed.",
                    "failure": "Unsupported or uncertain receipts, mismatches and read failures throw with cause and evidence including patch, before and available readbacks. Preserve evidence; never replay the write."
                },
                "guarded_line": {
                    "signature": "await guarded_line(path, before, after, {expected_source_sha256} = {})",
                    "input": "One local relative or absolute file path; two distinct, nonempty lines without CR, LF or NUL. Do not use virtual locators, UNC/device paths or drive-relative paths. An optional full SHA-256 must match the complete current snapshot.",
                    "results": {
                        "VERIFIED": "The unique old line was replaced in one hash-guarded patch and exact readback matched. Returns content, path, environment_id, before_sha256 and source_sha256.",
                        "UNCHANGED": "The old line was absent and the new line occurred once. Returns current content, path, environment_id and source_sha256 without writing.",
                        "AMBIGUOUS": "Either line repeated or both were present. No write; stop without switching edit forms."
                    },
                    "failure": "Missing line, incomplete snapshot, stale input, patch refusal or readback failure throws. Preserve available evidence, including the patch receipt after commit; never retry the write."
                },
                "replace_with_compensation": {
                    "signature": "await replace_with_compensation({path, source_sha256, text, guard?, check})",
                    "input": "A full original-byte SHA-256 and one existing nonempty UTF-8 file. Each version is bounded to 64 KiB. Optional guard rows are [path, source_sha256]. Call only when restoration is authorized.",
                    "results": {
                        "unchanged": "Exact bytes already match; check was not called.",
                        "verified": "Check returned true and the new bytes were read back.",
                        "compensated": "Check returned false; a post-write-hash-guarded reverse patch restored and verified the preimage. This is not success of the original action."
                    },
                    "failure": "Unconfirmed write, indeterminate check or failed readback throws with available receipts. Do not retry or infer rollback."
                },
                "boundary": "Declare exact preimages, guards and readbacks. No replay after uncertain or committed effects; compensation requires authorization and an explicit negative check."
            },
            "processes": {
                "helpers": ["command_scope", "exec_glob", "run_command", "await_command", "finish_stdin",
                    "save_command_streams"],
                "native": {"exec_command": ["arguments", "piped_input", "separate_streams", "output_custody"],
                    "manage_process": ["stdin_acknowledgement", "pipe_eof", "event_filter", "event_result",
                        "status_only", "status_result", "shutdown", "separate_streams"],
                    "inspect_files": ["list"]},
                "native_operations": {"manage_process": ["interact", "wait"], "inspect_files": ["list"]},
                "boundary": "Resume the owned handle; readiness, exit observation and compilation reuse are not freshly collected success. Separate streams require complete coverage. To recover both exact UTF-8 streams after a bounded stop, resume the same owner with await_command(error.evidence.terminal, {recover_streams:true}). A retired owner may return exact streams from its command ledger without a fresh execution; durable-history-only receipts and combined logs do not provide separate streams."
            },
            "declared_workflows": {
                "helpers": ["run_graph", "run_graph.each", "run_graph.frontier", "advance_plan_step",
                    "set_plan_status", "require_checks"],
                "native": {"update_plan": []},
                "boundary": "Declare dependencies, custom observation predicates and decision frontiers. Reports and successful calls alone do not satisfy the requested outcome."
            },
            "projections": {
                "helpers": ["extract_result", "emit_file_report", "format_tool_result"],
                "object": "output_projections",
                "boundary": "Projections do not replace original receipts or grant coverage. In a cell, Object.keys(output_projections) lists available methods."
            },
            "engineering": {
                "helpers": ["engineering_diff", "schema_fixture", "minimize_diagnostic"],
                "boundary": "Supply explicit resolved values, a bounded schema, or a bounded probe; these helpers do not infer changes or grant authority."
            },
            "cell_state": {
                "helpers": ["store", "load", "listKeys", "deleteStored", "notify", "image", "setTimeout", "clearTimeout"],
                "boundary": "Store compact exact identities, not replay instructions. State is runtime-local by default; the persist pragma requests durable named state (committed JSON values, not live JS closures)."
            }
        }
    });
    format!("{index:#}\n")
}
pub(crate) const EXEC_DESCRIPTION_TEMPLATE: &str = r#"Run raw JavaScript as an ES module, not JSON/Markdown; top-level await is supported, top-level return is invalid (use conditional blocks or return inside a function). No browser/Node globals or filesystem/network.
- {{nested_example}} Read named paths directly instead of listing them. Batch independent metadata, bounded reads, known helper lookups and continuations; when whole files are required: const reads = await read_files(["a.rs", "b.rs"], {full:true}); check each row.file_complete before using its contents. Print only the excerpts or fields the next decision needs, not the read receipts or whole corpus. Start required setup alongside independent reads of named inputs. In a fully specified workflow, keep construction, guards, writes, prescribed commands, independent saved-file readbacks and completion in the same cell; return to the model when interpretation changes the next action. For an already-specified exact replacement, when the read confirms the expected text and supplies its full source hash, use that receipt to submit the guarded replacement in the same cell rather than returning it to the model just to reuse it.
- {{delivery_guidance}}
- Paths resolve against the session cwd: use relative paths and omit workdir when working there. Use a native absolute path for an explicitly authorized file in another checkout; this does not expand permissions or worker write scope.
- For grouped literal edits use `await apply_patch_plan({replace:[[path,source_sha256,from,to,count?], ...]})` with the full original 64-character hash. On refusal use `load(result.draft_key)` when provided to correct only rejected entries under verified guards. Otherwise call `await tools.apply_patch(patchText)` with the `*** Begin Patch` envelope when registered; never send patches through shell commands. For tracked history only (not live verification), `await diff_turn_changes(paths?)` returns `{complete,files:[{path,before,after,diff?,diff_omitted?}],omitted,omitted_bodies,unmatched}`. Inspect `result.all_files` for all matched bodies in the same cell before storing; for saved adds/updates use `await review_patch(patch,beforeRows)` with complete original read_files rows for updates. See `context:exec-reference` → `/workflows/file_workflows`.
{{exec_command_lifecycle}}- Await every call: outstanding unawaited calls cause a cell error and cancellation, not rollback, and an uncaught rejection ends the cell. Earlier effects survive failure; recover receipts, never replay them. For independent file reads, prefer `read_files` (including per-path selectors). For other independent fallible calls, use `Promise.allSettled`, not fail-fast `Promise.all`, then print the selected values or failure fields, not the whole results array. Run builds and other commands that may write outside such batches; admission may serialize them on a resource or the workspace.
- A native failure exposes `tool_failure` (also on caught exceptions): read its `code`, `execution_state`, `effects`, `retry_safe`, `safe_next_actions` and `live_operations`. A settled failure with no effects or live operations needs only its stated correction or disposition, not external recovery. `execution_state:not_started` means execution did not start; `dispatch_state:not_admitted` rules out dispatch of the requested action, not housekeeping effects or other work. Neither grants retry permission; resume live work through its owner-issued handle rather than launching a duplicate. { timeout_ms } overrides a nested call's deadline; expiry does not settle the process.
- Output defaults to 10000 tokens; first-line // @exec: {"max_output_tokens": 40000} raises it (public cap 40000; configured limits may be lower). Request artifact_only_on_success:true only to receive a retained receipt instead of consuming inline streams. For a settled command's complete, hashed retained log, use `r.output_reference.artifact_id` and `select_output({artifact_id,selectors})` in the same cell for known lines or matches. For readable partial or unhashed logs use native `read_tool_output` without inferring complete capture. For a single command-log line or byte window, `select_output` follows exact continuation pages in the same cell. Use recovered `command_log_text` when present (otherwise use the exact native pages); this is combined log text, not separate stdout. Use `r.recovery.arguments` when present for advertised ranges (a preview or fallback may overlap prior output or omit other gaps); take only what the task needs and never rerun the producer. An oversized cell reports result_retained:true and outcome.recovery. For bulk JSON/metrics, print selected fields; never stringify an entire corpus to count or slice it.
- JS bindings reset per exec; store(key,value)/load(key) keep JSON-serializable values across cells, native results included. Retain parsed inputs that fit and project later with load; for large inputs store compact source-bound indexes and recovery handles, not full output objects or only the loader script. Integers outside JS's safe range become BigInt, which JSON.stringify rejects; prefer text(result) for native display. Use deleteStored to retire stale copies; listKeys() returns .keys and .next_after. By default this is runtime-local state. First-line // @exec: {"persist":true} requests durable named state across restart, not live functions.
- Deferred tools: ALL_TOOL_NAMES/ALL_TOOLS or resolve_tool("tool_search"); resolve_tool(name) returns a callable or `undefined` if unavailable; check before use. On a callable, `.description` is its core contract and `.section(name)` returns a listed detail section. For a declared section, `resolve_tool(name,{expect_section:{name:section,text:expected}})` returns a callable only on exact match, otherwise a diagnostic. Use the eager contracts below for ordinary calls; do not rediscover or print already-declared contracts. Invoke the returned function (const fn = resolve_tool(name); await fn(args)) or the exact declared tools namespace/member; discovery names are not interchangeable with JavaScript property paths. For a native group, resolve its advertised group name and pass `{operation, arguments}`, with the operation's input object inside `arguments`. For structured records, ask the read tool for `.section("structured")` or `.section("json_pointer")`, not its entire arguments union. Resolve known followups in-cell; never infer arguments from names. Follow namespace_instructions_ref and operation rules.

Helpers (for an on-demand capability index, read `context:exec-reference`; for native tool contracts, use `resolve_tool`):
- For an exact literal replacement on a generated or minified file, call `await apply_literal_edits(from, to, [{path, count: 1}])` to acquire the digest, apply the guarded change and verify the result without transferring the whole source. Supply `source_sha256` when the edit depends on a previously observed revision.
- For an authorized edit naming one existing local file and two distinct nonempty exact lines, with clear no-op and ambiguity handling, call `await guarded_line(path, before, after)` in the same cell; do not reimplement it. Use complete `VERIFIED` or `UNCHANGED` content when needed. On `AMBIGUOUS`, stop without switching edit forms; on refusal or failed readback preserve evidence and do not retry the write. Contract: `/workflows/file_workflows/guarded_line` in `context:exec-reference`.
- `await select_output({artifact_id, selectors, source_thread_id?, max_bytes?}, options?)`: select and consume retained output in the same cell. Returns complete native selections directly; routes eligible authenticated snapshot byte remainders through `recover_output`. Missing or mismatched identity stops the operation. Results remain in `initial.results` and `pages[].results`; for ordered line windows from one authenticated artifact, pass `{preserve_line_windows:true, expected_sha256, expected_bytes}` as the second argument with canonical hash and size.
- `await recover_output(initial, {max_calls?, max_bytes?})`: explicitly finish an already-retained native snapshot byte-selection receipt; returns {initial,pages,selection_complete}. Preserves the earlier acquisition checkpoint; follows only exact budget/page-limit remainders, never producers or arbitrary next actions. Defaults: 64 follow-up reads and 8 MiB of serialized receipts, including the initial receipt. Failures retain `.evidence`; no replay or permission grant.
- `await read_edit_evidence(pathOrSnapshot, start, end)`: print only the exact lines needed for a known edit and retain the full native snapshot. Inclusive bounds; returns `{artifact_id, sha256, bytes, start, end, text}`. Pass that locator instead of a path for adjacent lines from the original revision; use a fresh guard to edit the live file. Incomplete evidence fails with its native receipt.
- `await read_files(paths, {full?, concurrency?, revision?, source_hashes?, refresh_hashes?, line_ranges?, selectors_by_path?, outline?, symbols?})`. For structural reads, use `{outline:true}` or `{symbols:{[path]:[names...]}}` (all paths, 64 names total) instead of full, line_ranges or selectors_by_path. Up to 32 paths (empty input returns `[]` without a tool call); Promise.allSettled rows `{path,status,file_complete,value|reason}`; check `status` before accessing `value` (`reason` contains a rejected read's evidence). Only a fulfilled whole-file read has `file_complete: true`. Exact text is in `value.initial.results` or `value.pages[].results`. For known lines, line_ranges maps each requested path to inclusive [start,end] pairs (64 total; incompatible with full); a fulfilled `line_ranges` read has ordered `value.line_windows`. A window starting past EOF rejects the row; one ending past EOF has the actual `end` and `requested_end`, with `value.selection_complete: false`; file_complete is true only if the native selection covered the file. `selectors_by_path` takes native `read_file` selector arrays for every requested path (64 total; incompatible with `line_ranges` and `full`). Per-path receipts are in `value.initial`; check the native selection and search coverage. Explicit selectors can cover the whole file; partial selections and rejected rows are not complete. Use full_read_text only when the results deliver contiguous text for the whole file. A completed read exposes `row.criterion_evidence` when the final native receipt issued a source-inspection reference. The property is non-enumerable; access it explicitly, and the native owner still validates its scope and freshness. For repeated live reads, `refresh_hashes` maps paths to full source SHA-256s from prior reads of the same path, environment and representation. It can be used with either selector option to refresh windows already acquired. `value.unchanged === true` gives freshness evidence only (`file_complete: false`, no content or new coverage); it does not prove the prior read delivered the requested windows. Omit the hash for windows you still need to acquire. Changed or unlisted paths use the normal selection and completeness checks. The native `if_source_hash` snapshot limits apply. Cannot combine `refresh_hashes` with `revision` or `source_hashes`.
- For example, if admitted, `await tools.inspect_files({operation:"list", arguments:{path:"src", max_entries:20}})`.
- `await await_command(r, {max_bytes?, expected_exit_code?, recover_streams?})`: pass the complete receipt from `exec_command` or `manage_process` (`interact`) as r, not a reconstruction; for a new noninteractive command use `await run_command(args)` to launch once and collect in the same cell under the same limits. If a retained result has `compilation_evidence_reused`, `await_command` returns it unchanged without polling unless an exit code or exact streams were requested. It proves no new execution; use earlier evidence only if it still covers the current compilation inputs. A finished command returns at once. After closing stdin, use the final `.terminal` receipt from collecting that close result, not an earlier live receipt. For a command that ran, collects into {terminal,observations,exit_code,output} (limits: 300 seconds, 256 observations by default (maximum 1024), 4 MiB; max_bytes is not a display budget), where output joins observed display text, falling back to a complete retained transcript if empty; use `done.stdout` and `done.stderr` only if `done.streams_complete === true`; throws on failure to settle within the collection contract, keeping that object on `.evidence`. Collection can also settle a native no-match search or confirmed shutdown; use the terminal outcome to establish task success. For exact streams after owner retirement use retained recovery, not live polling; see `/workflows/processes` in `context:exec-reference`. For a deliberately nonzero exit, pass `expected_exit_code` to collect a matching, drained terminal receipt; the native exit code and failure status are unchanged. A collection limit is not process failure; resume only a live retained handle, never restart completed work.
- Use `full_read_text(row)` across pages, or `full_read_bytes(row)` for a complete original UTF-8 readback; neither reopens the file. Use `await advance_plan_step(prior, completedIndex, nextIndex)` for an explicit verified handoff in one revision-guarded update. For other plan updates use `set_plan_status(prior, [[index,status], ...], resolveIds?, {compact:true})`; resolve only explicitly verified requirements.
- For new UTF-8 artifacts use `await create_verified_text(path, content)` (create-only patch + exact byte readback; returns `{patch,readback}`); use `await verify_file_bytes(path, textOrUint8Array)` for an existing output. Exact readback receipts include `readback_sha256`. Both are bounded to 64 KiB. For a raw prefix bound to a prior original-byte digest, use await read_verified_prefix(path,{source_sha256,length?}) (one complete raw read up to 64 KiB; default prefix 3 bytes). For one text input (including empty), launch with `pipe_stdin:true` (non-TTY), then use `const {collection}=await finish_stdin(launch,text)` (send nonempty text once, close, collect; no relaunch). Save complete separate UTF-8 stdout/stderr from exit 0 with `await save_command_streams(collection, stdoutPath, stderrPath)` (or pass a complete native terminal receipt; new files, byte-verified, 64 KiB total). Use `await verify_paths_absent([path,...])` for absence rather than a read expected to fail. For grouped create + readback use `await create_verified_texts([[path,text], ...])` (returns `{patch,readbacks}`, one patch, 64 KiB total); use `readbacks[i].readback_sha256` for each verified file, also with `save_command_streams`. A successful return already verifies the bytes; no second read is needed. `apply_patch_plan` also supports line arrays and mixed edits. Include `remove:[[path,source_sha256], ...]` in the same plan for authorized file removals; it emits the native guard and delete hunk.
- `await save_selected_text(selection, path, index?)`: save one complete UTF-8 line or byte selection (up to 1 MiB) from an unmodified native read_tool_output receipt. Create only; compare original bytes through revision-guarded raw readback. Does not read that artifact again or replay the producer. On failure, retain `.evidence`; never retry an uncertain or committed write.
- Also there: run_graph, run_graph.frontier (declared steps and decision evidence), extract_result, ensure_json_value (skip an already-satisfied scalar edit), emit_file_report (render declared JSON fields), replace_with_compensation (declared conditional restoration), notify, image, setTimeout/clearTimeout."#;
const WAIT_DESCRIPTION_TEMPLATE: &str = r#"- Wait only after `exec` reports a live `Script running with cell ID ...`, for example after `yield_control()` or an input interruption. `exec` buffers output while an awaited continuation runs; a completed cell needs no wait.
- `wait` buffers output until an explicit yield, input activity, final completion or termination, or 10 minutes without output, nested-call completion or notification completion. An idle handoff leaves the cell running; inspect before waiting again.
- New user steering, internal completions, or agent messages with `trigger_turn: true` interrupt a held wait without terminating a still-valid cell.
- A pending explicit yield may precede a finished cell's retained terminal result. Follow the live cell ID until `wait` returns the terminal result and closes it."#;

pub fn build_exec_tool_description(
    has_nested_exec_command: bool,
    direct_only_tool_names: &[String],
) -> String {
    let delivery_guidance = "Finish in the cell that does the work: once the remaining steps are known and the final answer, such as a short status or JSON, can be built from their results, start that cell with // @exec: {\"deliver\": true}, await the work and any check the answer depends on (including tools.update_plan), and print only the answer computed from those results. That text becomes the final answer without another model call, so do not stop just to look at results first. Failed, unsettled or truncated work, pending evidence recovery and changed input can refuse cell delivery and return the cell's output, so you can continue normally: print no failure answer and write no else branch. Native gates apply automatically; unresolved plan obligations can still block the turn after cell delivery. After exact recovery, use an empty delivery retry only for an eligible retained answer. For required checks specific to the task, call require_checks({name: actual === expected, ...}) with evaluated booleans before plan closure or printing so a false or unknown check names what failed. Use a normal final for long reports or answers needing judgment.";
    let (nested_example, exec_command_lifecycle) = if has_nested_exec_command {
        (
            r#"Nested tools: const r = await tools.exec_command({program:"rg",args:["-n","pattern","src"]}); text(r); console.log aliases text. Use `program`/`args` for a known executable and literal arguments; use `cmd` when shell syntax or shell builtins are needed."#,
            r#"- exec_command waits for the command, so one await and text(r) normally finish it: r.output is display text and r.exit_code its status. A failed command does not throw, and the host reports the failure in the cell output even when unprinted, so a read or inspection after it needs no check; check r.exit_code only before a step that must not run after a failure. If r.session_id is present, including after process exit while output remains unread, collect it before treating the result as terminal. If admitted, for a single manual observation use `await tools.manage_process({operation:"interact", arguments:{session_id:r.session_id, incarnation:r.session_capabilities.incarnation, chars:""}})`; for a complete collection, prefer `await_command(r)`. To accept parsed output as a successful result, require exit_code === 0 and complete expected records; streams_complete authenticates neither. Use stdout/stderr when streams_complete is true; a display string is not exact data. retained_output, when present, is the whole transcript, not another delta. Readiness, status and grouped waits do not collect output.
"#,
        )
    } else {
        ("No nested `exec_command` is registered. `console.log` aliases `text`.", "")
    };
    let mut description = EXEC_DESCRIPTION_TEMPLATE
        .replace("{{delivery_guidance}}", delivery_guidance)
        .replace("{{nested_example}}", nested_example)
        .replace("{{exec_command_lifecycle}}", exec_command_lifecycle);
    if !direct_only_tool_names.is_empty() {
        description.push_str("\n\nDirect-only tools omitted from `ALL_TOOLS`: ");
        for (index, name) in direct_only_tool_names.iter().enumerate() {
            if index > 0 {
                description.push_str(", ");
            }
            description.push('`');
            description.push_str(name);
            description.push('`');
        }
        description.push_str(". Call these through their direct model tool interface using the schema advertised there, not through `exec`.");
    }
    // The grammar is stable; callers can append eager built-in contracts to
    // this description. External inventory changes stay lazy.
    description.push_str("\n\n");
    description.push_str(LAZY_NESTED_TOOL_SCHEMA_GUIDANCE);

    description
}

pub fn build_wait_tool_description() -> &'static str {
    WAIT_DESCRIPTION_TEMPLATE
}
