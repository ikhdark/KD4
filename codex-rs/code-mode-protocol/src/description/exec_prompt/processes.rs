//! Command dispatch, collection, and the separate wait tool.

const NESTED_COMMANDS: &str = concat!(
    r#"Routine commands: `const done = await run_command({program:"git",args:["status","--short"]}); text(done)` launches once and collects noninteractive work. "#,
    "console.log aliases text. Use `program`/`args` for literal arguments and `cmd` for shell syntax or builtins.",
);
const COMMAND_RESULTS: &str = concat!(
    "- Require successful completion before dependent work. Check done.ok and terminal outcome; compilation_evidence_reused is not a fresh execution. ",
    "Unexpected exits reject with error.evidence. Use done.output for display, done.stdout and done.stderr for exact data only when done.streams_complete is true.\n",
);
const NO_NESTED_COMMANDS: &str = concat!(
    "No native `exec_command` is registered. ",
    "`console.log` aliases `text`.",
);

pub(super) fn guidance(has_nested_exec_command: bool) -> (&'static str, &'static str) {
    if has_nested_exec_command {
        (
            NESTED_COMMANDS,
            COMMAND_RESULTS,
        )
    } else {
        (
            NO_NESTED_COMMANDS,
            "",
        )
    }
}

pub(super) const COLLECTION: &str = concat!(
    "- For interactive input, readiness, deliberate handback (including broad rg) or inspecting failure, use `const r = await tools.exec_command(args)`. ",
    "It waits but returns nonzero exits as receipts (r.output, r.exit_code); r.session_id can mean running or unread output. ",
    "Collect with `await await_command(r)` before treating it as final; pass {expected_exit_code} as second argument for a known nonzero exit. ",
    "If collection hits a limit and error.evidence.terminal still has an owned polling handle, resume with await_command(error.evidence.terminal); keep error.evidence.observations. Limits, result fields and stdin: `/workflows/processes`.",
);

pub(super) const WAIT: &str = concat!(
    "Use it only after `exec` reported `",
    script_running!(),
    " ...`, and repeat until it returns the terminal result. New input or an agent message ends a wait without stopping the cell.",
);

pub(crate) const COMMAND_SCOPE: &str = concat!(
    "For repeated local commands outside the session cwd: `const launch=command_scope({workdir}); const r=await launch(request)`. ",
    "Defaults may include env. Each request overrides fields (env replaces, not merges); a second argument passes options to exec_command. ",
    "Inspect r and collect a noninteractive live handle with await_command(r).",
);
pub(crate) const EXEC_GLOB: &str = concat!(
    r#"When a local program needs explicit file arguments, use `const r=await exec_glob({program,args},{path,include_paths:["**/*.js"]})`. "#,
    "Patterns are case-sensitive and relative to path; inspect_files/list must return 1–128 files or file links with complete coverage of the requested walk. ",
    "Appends sorted paths to argv in the session cwd (no shell or workdir override). ",
    "Returns the launch receipt; collect a noninteractive live handle with await_command(r).",
);
pub(crate) const FINISH_STDIN: &str = concat!(
    "For one text input and EOF: `const launch=await tools.exec_command({program,args,pipe_stdin:true,yield_time_ms:250})` (non-TTY). ",
    "Only on an owned running pipe with stdin and close_stdin, use `const {collection}=await finish_stdin(launch,chars)`. ",
    "Sends once (empty means EOF only), closes the same pipe and returns {sent,eof,collection,terminal} with prior observations in collection. ",
    "Keep error.evidence (failure.terminal on unexpected exit); never resend, reclose or relaunch on uncertainty. ",
    "Use manage_process/interact for multiple inputs.",
);
pub(crate) const SAVE_COMMAND_STREAMS: &str = concat!(
    "With write authority for two new paths, `await save_command_streams(collection,stdoutPath,stderrPath)` creates and byte-verifies both files (64 KiB total). ",
    "Pass the collection or a native receipt with a drained zero exit and both complete original UTF-8 byte ranges, never combined output, decoded pipes or a final suffix. ",
    "Use readbacks[i].readback_sha256; do not replay a committed or uncertain write.",
);

pub(super) fn processes() -> serde_json::Value {
    serde_json::json!({
        "helpers": ["command_scope", "exec_glob", "run_command", "await_command", "finish_stdin",
            "save_command_streams"],
        "command_scope": COMMAND_SCOPE,
        "exec_glob": EXEC_GLOB,
        "finish_stdin": FINISH_STDIN,
        "launch": "exec_command returns nonzero exits as receipts, which the host reports even when unprinted; dispatch or deadline errors can reject. success is optional: do not require success === true, but an explicit false is not success. To accept parsed output as a successful result require exit_code === 0 and complete expected records; streams_complete authenticates neither. retained_output, when present, is the whole transcript, not another delta. session_id can remain after process exit while output is unread; readiness, status and grouped waits do not collect output. For one manual observation use tools.manage_process({operation:'interact', arguments:{session_id:r.session_id, incarnation:r.session_capabilities.incarnation, chars:''}}).",
        "run_command": concat!(
            "await run_command(execArgs) launches one noninteractive command (no pipe_stdin or tty) and collects it with the default limits; it takes no options. await await_command(r, {max_wait_ms?, max_bytes?, expected_exit_code?, recover_streams?, max_observations?, on_progress?}) collects a receipt from exec_command or manage_process. Pass r unchanged, not a reconstruction. A finished command returns at once. ",
            "Both return {terminal,observations,exit_code,ok,success,output}, with stdout, stderr and streams_complete when exact. Unattended non-TTY commands with closed input continue across silence and 300-second windows for up to 1 hour; other commands get 300 seconds. An explicit max_wait_ms (5000–300000) is one total budget. ",
            "max_bytes (4 MiB) bounds the evidence, not the display. output joins the observed display text, or is a complete retained transcript if that is empty; output_reduced:true means a chunk was reduced, so never parse it as JSON or JSONL."
        ),
        "outcomes": concat!(
            "ok requires a clean drained zero exit; success mirrors the terminal outcome when known. Collection also settles a native no-match, a direct comparison reporting differences_found and a confirmed shutdown. Partial paths and formatting failures are not passes; use the terminal outcome to establish task success. ",
            "expected_exit_code collects a matching drained terminal receipt; the native exit code and failure status are unchanged. ",
            "A result with compilation_evidence_reused is returned without polling unless an exit code or exact streams were requested. It proves no new execution; use the earlier evidence only if it still covers the current compilation inputs. ",
            "After closing stdin, use the final .terminal receipt from collecting that close result, not an earlier live receipt. A collection limit is not process failure."
        ),
        "collection": "await_command(receipt,options) also accepts max_observations (1–1024; default 256) and an optional on_progress(copy) before polling: return true to continue. Stopping observation does not stop the process. Inspect error.evidence for the current handle. Positive max_bytes is bounded to 65536–4194304.",
        "save_command_streams": SAVE_COMMAND_STREAMS,
        "native": {"exec_command": ["arguments", "piped_input", "separate_streams", "output_custody"],
            "manage_process": ["stdin_acknowledgement", "pipe_eof", "event_filter", "event_result",
                "status_only", "status_result", "shutdown", "separate_streams"],
            "inspect_files": ["list"]},
        "native_operations": {"manage_process": ["interact", "wait"], "inspect_files": ["list"]},
        "boundary": "For long noninteractive work await_command retains the same live handle and accumulated observations across wait windows; no custom poll loop. Explicit max_wait_ms is a total, not per poll. Resume the owned handle; readiness, exit observation and compilation reuse are not freshly collected success. Separate streams require complete coverage. To recover both exact UTF-8 streams after a bounded stop, resume the same owner with await_command(error.evidence.terminal, {recover_streams:true}). A retired owner may return exact streams from its command ledger without a fresh execution; durable-history-only receipts and combined logs do not provide separate streams."
    })
}
