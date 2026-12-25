//! Owns checking that the helper executables Codex needs are present.

use codex_code_mode::ProcessOwnedCodeModeSessionProvider;
use codex_code_mode_protocol::CodeModeSessionProvider;
use codex_install_context::InstallContext;

use crate::doctor::CheckStatus;
use crate::doctor::DoctorCheck;
use crate::doctor::probe_command::command_version_lines;

// Labels of this check's details; the human report finds them by these.
pub(super) const SEARCH_PROVIDER_LABEL: &str = "search provider";
pub(super) const SEARCH_COMMAND_LABEL: &str = "search command";
pub(super) const SEARCH_READINESS_LABEL: &str = "search command readiness";

/// Use the same override and sibling discovery as the runtime. Finding the host
/// is necessary for tool calls, but does not prove a compatible IPC handshake.
pub(in crate::doctor) fn code_mode_check() -> DoctorCheck {
    match ProcessOwnedCodeModeSessionProvider::default().availability() {
        Ok(()) => DoctorCheck::new(
            "runtime.code_mode",
            "code-mode",
            CheckStatus::Ok,
            "Code Mode host located",
        ),
        Err(error) => DoctorCheck::new(
            "runtime.code_mode",
            "code-mode",
            CheckStatus::Fail,
            "Code Mode host not found; tool calls are unavailable",
        )
        .detail(format!("host discovery: {error}"))
        .remediation(
            "Restore codex-code-mode-host.exe beside codex.exe or correct CODEX_CODE_MODE_HOST_PATH.",
        ),
    }
}

/// Native file search requires the same trusted helper used at tool admission.
/// A legacy command on PATH is not a substitute; never run it for this check.
pub(in crate::doctor) async fn search_check() -> DoctorCheck {
    const REPAIR: &str = "Restore the bundled ripgrep from the same package or local publish as codex.exe.";
    let (rg_command, _lease) = match InstallContext::current().open_bundled_rg() {
        Ok(command) => command,
        Err(err) => {
            let mut details = vec![
                format!("{SEARCH_PROVIDER_LABEL}: bundled"),
                format!("{SEARCH_READINESS_LABEL}: {err}"),
            ];
            // Thread search can still use PATH on an unpinned build. Report
            // that candidate separately without executing an untrusted helper.
            if let Ok((command, _lease)) = InstallContext::current().rg_command_for_launch() {
                match which::which(&command) {
                    Ok(path) => details.push(format!(
                        "thread search command (not executed): {}",
                        path.display()
                    )),
                    Err(error) => details.push(format!("thread search command: {error}")),
                }
            }
            return DoctorCheck::new(
                "runtime.search",
                "search",
                CheckStatus::Warning,
                "native file search unavailable: no verified bundled ripgrep",
            )
            .details(details)
            .remediation(REPAIR);
        }
    };
    let mut details = vec![
        format!("{SEARCH_COMMAND_LABEL}: {}", rg_command.display()),
        format!("{SEARCH_PROVIDER_LABEL}: bundled"),
    ];

    let status = match command_version_lines(&rg_command).await {
        Ok(lines) => {
            details.push(format!("{SEARCH_READINESS_LABEL}: {}", lines[0]));
            CheckStatus::Ok
        }
        Err(err) => {
            details.push(format!("{SEARCH_READINESS_LABEL}: {err}"));
            CheckStatus::Warning
        }
    };

    let summary = match status {
        CheckStatus::Ok => "search is OK (bundled)".to_string(),
        CheckStatus::Warning => "search command could not be verified".to_string(),
        CheckStatus::Fail => unreachable!(),
    };
    let mut check = DoctorCheck::new("runtime.search", "search", status, summary).details(details);
    if status != CheckStatus::Ok {
        check = check.remediation(REPAIR);
    }
    check
}
