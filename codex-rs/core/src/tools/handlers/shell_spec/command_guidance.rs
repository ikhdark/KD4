//! Owns the prose that tells the model how to run commands.

use codex_tools::ToolSpec;

pub(super) const COMMAND_LAUNCH: &str = "Runs an executable through `program`/`args`, or explicit PowerShell 7 source through `cmd` or `script_body`";

pub(super) const DO_NOT_RESTART: &str = "do not restart the command while it is live or its effects are uncertain.";

pub(super) const CARGO_LAUNCH: &str = "Launch Cargo directly with `program:\"cargo\"`, literal `args` and its environment overrides (such as TEMP or CARGO_TARGET_DIR) in `env`, not through a shell.";

pub(super) const FILESYSTEM_SAFETY: &str = "Filesystem safety: keep destructive operations in one shell, resolve recursive delete or move targets inside the intended directory first, and avoid unresolved variables or globs.";

// One wording per Windows rule, for the registered and the eager description.
const WINDOWS_RG_WILDCARDS: &str = "PowerShell does not expand wildcard paths for native `rg`: search a literal parent directory with `--glob`.";
const WINDOWS_FAILED_STEPS: &str = "In a multi-step PowerShell script, a failed native command or non-terminating cmdlet error does not stop later steps, and a final zero exit does not prove earlier ones succeeded: use `-ErrorAction Stop` on required cmdlets and check `$LASTEXITCODE` before dependent steps.";
const WINDOWS_INTERPRETER_CODE: &str = "Pass multiline Python or other interpreter code as one literal argument: `program` with `args:[\"-c\", code]`.";
const WINDOWS_DELETE_AND_MOVE: &str = "For deletes and moves use `Remove-Item` / `Move-Item` with `-LiteralPath`; do not hand PowerShell-enumerated paths to `cmd /c` or another shell.";
const WINDOWS_BACKGROUND_HELPER: &str = "Launch background helpers and services with `Start-Process -WindowStyle Hidden` unless the user explicitly asked for a visible window.";
const WINDOWS_EXIT_STATUS: &str = "For a direct program launch, exit_code reports that executable's status; PowerShell reports the script's status.";

pub(super) const DEPENDENT_LAUNCH_GUIDANCE: &str = "For dependent launches, require successful prerequisite receipts (Code Mode: declare run_graph deps or check receipts before calling). A failed required patch, build or configuration change blocks its workload. Verify the selected entrypoint or executable contains the safeguard. Resolve explicit config path/home overrides and the selected process's effective environment before probing default homes. Model access, offline operation and disposable homes do not authorize provisioning or account, firewall, ACL, proxy or trust changes. If setup is prohibited, stop the dependent launch; do not change routes.";

pub(super) fn windows_shell_guidance() -> &'static str {
    static RULES: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!(
            r#"

Windows safety rules (apply when executing in a Windows environment, regardless of the host OS):
- {WINDOWS_RG_WILDCARDS} For example `rg -n "version" src --glob "*.rs"`.
- PowerShell `foreach` statements cannot feed a pipeline directly. Collect first: `$rows = foreach ($item in $items) {{ $item }}; $rows | Out-String`.
- {WINDOWS_FAILED_STEPS} Guard genuinely optional paths explicitly rather than ignoring required failures. {WINDOWS_EXIT_STATUS}
- {WINDOWS_INTERPRETER_CODE} It needs no shell quoting. In shell source, prefer a literal PowerShell here-string piped to the selected interpreter's stdin over nested `-c` quoting. Keep diagnostic projections in named steps rather than deeply nested expressions.
- {WINDOWS_DELETE_AND_MOVE}
- {WINDOWS_BACKGROUND_HELPER}"#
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

/// Whether a registered description still carries the Windows rules.
pub(crate) fn has_windows_shell_guidance(description: &str) -> bool {
    description.contains(windows_shell_guidance())
}

/// Eager prompt projection of the exec_command contract. Every request repeats this text; the
/// registered description keeps the complete search, Windows and launch guidance, which
/// resolve_tool serves as sections.
pub(crate) fn eager_exec_command_description(windows_environment: bool) -> String {
    let windows = if windows_environment {
        format!(
            "\n\
             Windows: {CARGO_LAUNCH} {WINDOWS_RG_WILDCARDS} {WINDOWS_DELETE_AND_MOVE} {WINDOWS_BACKGROUND_HELPER} \
             {WINDOWS_INTERPRETER_CODE} {WINDOWS_FAILED_STEPS} {WINDOWS_EXIT_STATUS}"
        )
    } else {
        String::new()
    };
    format!(
        "{COMMAND_LAUNCH}, and returns when it finishes. \
         One that outlives its wait, or an ordinary command that is silent for {stall} ms, returns a live session_id instead; {DO_NOT_RESTART} \
         Collect it with `await await_command(r)`, or interact through `await tools.manage_process({{operation:\"interact\", arguments:{{session_id:r.session_id, incarnation:r.session_capabilities.incarnation, ...}}}})`: \
         chars sends input, empty chars polls, terminate:true requests cancellation.\n\
         Search: prefer search_files when available, and read a known path directly. \
         Find unknown filenames with `rg --files <literal-root> --glob '<pattern>'`. \
         rg skips hidden and ignored files unless told otherwise; it exits 1 for no matches and 2 for errors.\n\
         {FILESYSTEM_SAFETY}{windows}\n\
         {DEPENDENT_LAUNCH_GUIDANCE}\n\
         More, by section: `resolve_tool(\"exec_command\")` has piped_input, separate_streams, output_custody and arguments (tty, login, stall_timeout_ms); \
         `resolve_tool(\"manage_process\")` has pipe_eof, event_filter (wait for a ready line), status_only and shutdown.",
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
