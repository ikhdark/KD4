//! Command dispatch, collection, and the separate wait tool.

const NESTED_COMMANDS: &str =
    r#"Nested tools: const r = await tools.exec_command({program:"rg",args:["-n","pattern","src"]}); text(r); console.log aliases text. Use `program`/`args` for a known executable and literal arguments; use `cmd` when shell syntax or shell builtins are needed."#;
const COMMAND_RESULTS: &str = r#"- exec_command waits for the command: r.output is display text and r.exit_code its status; a nonzero exit returns a receipt and does not throw. If r.session_id is present, collect it with `await await_command(r)` before treating the result as final. Require a successful finished receipt before dependent work.
"#;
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

pub(super) const COLLECTION: &str = r#"- `const done = await run_command(args)` launches a noninteractive command and collects it; `await await_command(r)` collects a live receipt r from exec_command or manage_process. Both return {terminal,exit_code,ok,success,output,...} and reject on an unexpected nonzero exit with the receipt in error.evidence. When the failure is the result to read, use exec_command, or await_command(r,{expected_exit_code}). output is display text: for exact data use done.stdout and done.stderr, and only if done.streams_complete is true. If a limit ends collection, resume the live handle; never restart the command. Limits and stdin: `/workflows/processes`."#;

pub(super) const WAIT: &str = concat!(
    "Use it only after `exec` reported `",
    script_running!(),
    " ...`, and repeat until it returns the terminal result. New input or an agent message ends a wait without stopping the cell.",
);

pub(super) fn processes() -> serde_json::Value {
    serde_json::json!({
        "helpers": ["command_scope", "exec_glob", "run_command", "await_command", "finish_stdin",
            "save_command_streams"],
        "command_scope": "const launch=command_scope({workdir,env?}); await launch(request,options?) invokes local exec_command with shallow defaults (an explicit env replaces the default). Inspect and collect the original receipt.",
        "exec_glob": "await exec_glob({program,args?,...},{path,include_paths,...}) appends sorted matching paths to local argv in the session cwd, not a shell. Requires a complete nonempty inspect_files/list of at most 128 files or symlinks. Returns the launch receipt, not terminal collection.",
        "finish_stdin": "await finish_stdin(launch,chars) for a running owned pipe with stdin and close_stdin sends nonempty text once, closes that same pipe, then collects including earlier observations. Returns {sent,eof,collection,terminal}. On failure inspect error.evidence including failure; do not resend, reclose or relaunch on uncertainty.",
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
        "save_command_streams": "await save_command_streams(receipt,stdoutPath,stderrPath) creates and verifies two new files from a drained zero-exit command with both original UTF-8 streams (64 KiB total) and exact full byte ranges. Never substitute combined output, decoded pipes or a final suffix. Requires write authority for both targets.",
        "native": {"exec_command": ["arguments", "piped_input", "separate_streams", "output_custody"],
            "manage_process": ["stdin_acknowledgement", "pipe_eof", "event_filter", "event_result",
                "status_only", "status_result", "shutdown", "separate_streams"],
            "inspect_files": ["list"]},
        "native_operations": {"manage_process": ["interact", "wait"], "inspect_files": ["list"]},
        "boundary": "For long noninteractive work await_command retains the same live handle and accumulated observations across wait windows; no custom poll loop. Explicit max_wait_ms is a total, not per poll. Resume the owned handle; readiness, exit observation and compilation reuse are not freshly collected success. Separate streams require complete coverage. To recover both exact UTF-8 streams after a bounded stop, resume the same owner with await_command(error.evidence.terminal, {recover_streams:true}). A retired owner may return exact streams from its command ledger without a fresh execution; durable-history-only receipts and combined logs do not provide separate streams."
    })
}
