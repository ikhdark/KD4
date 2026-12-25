//! Command dispatch, collection, and the separate wait tool.

pub(super) fn guidance(has_nested_exec_command: bool) -> (&'static str, &'static str) {
    if has_nested_exec_command {
        (
            r#"Nested tools: const r = await tools.exec_command({program:"rg",args:["-n","pattern","src"]}); text(r); console.log aliases text. Use `program`/`args` for a known executable and literal arguments; use `cmd` when shell syntax or shell builtins are needed."#,
            r#"- exec_command waits for the command, so one await and text(r) normally finish it: r.output is display text and r.exit_code its status. Do not require success === true: the field is optional. An explicit false is not success. Nonzero exits return receipts; the host reports failures even when unprinted. Dispatch or deadline errors can reject. Keep independent reads separate from success gates; require a successful terminal receipt before dependent work. If r.session_id is present, including after process exit while output remains unread, collect it before treating the result as terminal. If admitted, for a single manual observation use `await tools.manage_process({operation:"interact", arguments:{session_id:r.session_id, incarnation:r.session_capabilities.incarnation, chars:""}})`; for a complete collection, prefer `await_command(r)`. To accept parsed output as a successful result, require exit_code === 0 and complete expected records; streams_complete authenticates neither. Use stdout/stderr when streams_complete is true; a display string is not exact data. retained_output, when present, is the whole transcript, not another delta. Readiness, status and grouped waits do not collect output.
"#,
        )
    } else {
        (
            concat!(
                "No native `exec_command` is registered. ",
                "`console.log` aliases `text`.",
            ),
            "",
        )
    }
}

pub(super) const COLLECTION: &str = concat!(
    "- `await await_command(r, {max_wait_ms?, max_bytes?, expected_exit_code?, recover_streams?})`: pass the complete receipt from `exec_command` or `manage_process` (`interact`) as r, not a reconstruction; for a new noninteractive command use `await run_command(args)` to launch once and collect in the same cell under the same limits. ",
    "If a retained result has `compilation_evidence_reused`, `await_command` returns it unchanged without polling unless an exit code or exact streams were requested. ",
    "It proves no new execution; use earlier evidence only if it still covers the current compilation inputs. ",
    "A finished command returns at once. ",
    "After closing stdin, use the final `.terminal` receipt from collecting that close result, not an earlier live receipt. ",
    "For a command that ran, collects into {terminal,observations,exit_code,ok,success,output} (limits: unattended non-TTY closed-input commands automatically continue across silence and 300-second windows for up to 1 hour total; other commands 300 seconds. ",
    "Explicit max_wait_ms (5000–300000) sets a single total budget. ",
    "256 observations by default (maximum 1024), 4 MiB; max_bytes is not a display budget), where output joins observed display text, falling back to a complete retained transcript if empty. ",
    "If any observed chunk was reduced, done.output_reduced is true; never parse display text as JSON or JSONL; use `done.stdout` and `done.stderr` only if `done.streams_complete === true`. ",
    "`run_command` and `await_command` reject unexpected nonzero exits and collection failures; inspect caught `.evidence` rather than checking a return value after rejection. ",
    "When the failure itself is the result to read, as with a build or check, use `exec_command` or catch. ",
    "ok requires a clean drained zero exit; success mirrors the terminal outcome when known. ",
    "Collection can also settle a native no-match, a direct comparison reporting differences_found, or confirmed shutdown. ",
    "Partial paths and formatting failures are not passes; use the terminal outcome to establish task success. ",
    "For exact streams after owner retirement use retained recovery, not live polling; see `/workflows/processes` in `",
    exec_reference_locator!(),
    "`. ",
    "For a deliberately nonzero exit, pass `expected_exit_code` to collect a matching, drained terminal receipt; the native exit code and failure status are unchanged. ",
    "A collection limit is not process failure; resume only a live retained handle, never restart completed work.",
);

pub(super) const WAIT: &str = r#"- Wait only after `exec` reports a live `Script running with cell ID ...`, for example after `yield_control()` or an input interruption. `exec` buffers output while an awaited continuation runs; a completed cell needs no wait.
- `wait` buffers output until an explicit yield, input activity, final completion or termination, or 10 minutes without output, nested-call completion or notification completion. An idle handoff leaves the cell running; inspect before waiting again.
- New user steering, internal completions, or agent messages with `trigger_turn: true` interrupt a held wait without terminating a still-valid cell.
- A pending explicit yield may precede a finished cell's retained terminal result. Follow the live cell ID until `wait` returns the terminal result and closes it."#;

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
