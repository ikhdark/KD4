//! Owns the prose that tells the model how to run commands.

use codex_tools::ToolSpec;

pub(super) const COMMAND_LAUNCH: &str = "Runs an executable through `program`/`args`, or explicit PowerShell 7 source through `cmd` or `script_body`";

pub(super) const DO_NOT_RESTART: &str = "do not restart the command while it is live or its effects are uncertain.";

pub(super) const FILESYSTEM_SAFETY: &str = "Filesystem safety: keep destructive operations in one shell, resolve recursive delete or move targets inside the intended directory first, and avoid unresolved variables or globs.";

const WINDOWS_EXIT_STATUS: &str = "For a direct program launch, exit_code reports that executable's status; PowerShell reports the script's status.";

pub(super) const DEPENDENT_LAUNCH_GUIDANCE: &str = "For dependent launches, require successful prerequisite receipts (Code Mode: declare run_graph deps or check receipts before calling). A failed required patch, build or configuration change blocks its workload. Verify the selected entrypoint or executable contains the safeguard. Resolve explicit config path/home overrides and the selected process's effective environment before probing default homes. Model access, offline operation and disposable homes do not authorize provisioning or account, firewall, ACL, proxy or trust changes. If setup is prohibited, stop the dependent launch; do not change routes.";

pub(super) fn windows_shell_guidance() -> &'static str {
    static RULES: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!(
            r#"

Windows safety rules (apply when executing in a Windows environment, regardless of the host OS):
- PowerShell does not expand wildcard paths for native `rg`. Search a literal parent directory with `--glob` instead, for example `rg -n "version" src --glob "*.rs"`.
- PowerShell `foreach` statements cannot feed a pipeline directly. Collect first: `$rows = foreach ($item in $items) {{ $item }}; $rows | Out-String`.
- In a multi-step PowerShell script, a failed native command or non-terminating cmdlet error does not stop later steps, and a final zero exit does not prove earlier ones succeeded: use `-ErrorAction Stop` on required cmdlets and check `$LASTEXITCODE` before dependent steps. Guard genuinely optional paths explicitly rather than ignoring required failures. {WINDOWS_EXIT_STATUS}
- For multiline Python or other interpreter code, pass it as one literal argument (`program` with `args:["-c", code]`), which needs no shell quoting. In shell source, prefer a literal PowerShell here-string piped to the selected interpreter's stdin over nested `-c` quoting. Keep diagnostic projections in named steps rather than deeply nested expressions.
- For deletes and moves prefer `Remove-Item` / `Move-Item` with `-LiteralPath`; do not hand PowerShell-enumerated paths to `cmd /c` or another shell.
- When using `Start-Process` to launch a background helper or service, pass `-WindowStyle Hidden` unless the user explicitly asked for a visible interactive window."#
        )
    });
    RULES.as_str()
}

/// Keep the platform-independent rule while omitting Windows-only instructions
/// when every selectable execution environment has a known POSIX cwd.
pub(crate) fn omit_windows_shell_guidance(spec: &mut ToolSpec) {
    if let ToolSpec::Function(tool) = spec {
        tool.description = tool.description.replace(windows_shell_guidance(), "");
    }
}

/// Eager prompt projection of the exec_command contract. Every request repeats this text; the
/// registered description keeps the complete search, Windows and launch guidance, which
/// resolve_tool serves as sections.
pub(crate) fn eager_exec_command_description(windows_environment: bool) -> String {
    let windows = if windows_environment {
        format!(
            "\n\
             Windows: Launch Cargo directly with `program:\"cargo\", args:[...], env:{{...}}` (including TEMP or CARGO_TARGET_DIR overrides), not shell setup followed by Cargo. \
             PowerShell does not expand wildcards for native `rg`, so use --glob. \
             Use `-LiteralPath` for deletes and moves, and `Start-Process -WindowStyle Hidden` for background helpers. \
             Pass multiline interpreter code as one literal argument: `program` with `args:[\"-c\", code]`. \
             In a multi-step PowerShell script a failed native command does not stop later steps: check `$LASTEXITCODE` before dependent steps. \
             {WINDOWS_EXIT_STATUS}"
        )
    } else {
        String::new()
    };
    format!(
        "{COMMAND_LAUNCH}, and returns when it finishes; one that outlives its wait returns a live session_id, which can remain after process exit while output is unread. \
         A silence observation can return earlier: ordinary commands default to {stall} ms without stdout/stderr; recognized validation commands disable that default. \
         This observation does not terminate the process. \
         Do not restart a command while it is live or its effects are uncertain.\n\
         With a live session_id: `await await_command(r)` collects it to completion. \
         To interact with the same live handle, use `await tools.manage_process({{operation:\"interact\", arguments:{{session_id:r.session_id, incarnation:r.session_capabilities.incarnation, ...}}}})`: chars sends input, empty chars with yield_time_ms polls, terminate:true requests owned cancellation (shutdown_confirmed is the owner disposition, not proof of descendant cleanup; see the `interact` shutdown contract), and event_filter:{{contains:[\"READY\"],timeout_ms:5000}} waits for a literal. \
         In event_filter mode omit input, yield and output-budget options; inspect subscription_end, exit_status, events, history_complete and output_cursor, not output/exit_code. \
         A subscription timeout does not settle the command. \
         Collect final output with ordinary process interaction. \
         Stop ordinary polling when a result has no session_id.\n\
         Search: read a known path directly. \
         Find unknown filenames with `rg --files <literal-root> --glob '<pattern>'`, then use the returned paths; `rg -l` lists matching files and scoped `rg -n` shows matches. rg skips hidden and ignored files unless told otherwise; raw rg exits 1 for no matches and 2 for errors. \
         For wrapped searches use the owner's terminal search_no_match classification, not a shell exit code alone. \
         Prefer read_file selectors over shell paging.\n\
         {FILESYSTEM_SAFETY}{windows}\n\
         {DEPENDENT_LAUNCH_GUIDANCE}\n\
         This covers launches, polling, readiness, cancellation and resume with no contract lookup; for piped input launch with pipe_stdin:true and a short yield, send chars with stdin capability (use acknowledge_only:true if output requires EOF), then close separately with close_stdin:true and empty chars on the same close-capable handle (details: exec_command `piped_input`; `manage_process` operation `interact`). \
         For exact stdout/stderr and completeness fields, ask either tool for `separate_streams`. \
         For observation-only waits or status, see the `manage_process` `interact` contract; retained-output identity, capture and delivery: `resolve_tool(\"exec_command\").section(\"output_custody\")`. \
         For tty, login and stall_timeout_ms use `section(\"arguments\")`.",
        stall = crate::exec::DEFAULT_COMMAND_STALL_TIMEOUT_MS,
    )
}

pub(super) fn rg_search_admission_guidance() -> &'static str {
    r#"Search guidance:
- Read a supplied or already-known exact path directly; do not enumerate filenames merely to rediscover it. When the filename is unknown, first use `rg --files <literal-root> --glob '<pattern>'`, for example `rg --files codex-rs --glob '*remote*'`, then use the returned paths. Never pass guessed filenames or wildcard paths directly to `rg`.
- Use `rg -l` when only matching filenames are needed; use scoped `rg -n` when matching content is needed. `rg` skips hidden directories and ignored files by default, with or without matches; add `--hidden` when the scope can include dot-directories such as `.config` or `.github`.
- Keep separate searches and reads in separate tool calls, optionally batched; do not semicolon-chain `rg` searches and file reads into one shell call. Inspect each result: `rg` exit 0 means matches, 1 means no matches, and 2 means the search failed. Correct only the failed search; retain successful sibling results and do not rerun the batch.
- Prefer native `read_file` with batched selectors over `Get-Content | Select-Object` paging when available. Keep shell reads for required encoding, streaming, or transformations.
- Omit `max_output_tokens` unless deliberately requesting a smaller display; the host enforces output caps. When output is truncated, recover only missing evidence from the retained artifact."#
}
