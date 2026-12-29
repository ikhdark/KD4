//! Limits on what a command can establish, independent of launch permission,
//! exit status, receipt ownership, freshness and the observed workload result.

use codex_shell_command::launch::CommandClass;
use codex_shell_command::launch::is_launcher;
use codex_shell_command::launch::tool_class;

/// Whether a command cannot be a run of changed code: it only reads, builds, checks or tests, or
/// its name does not tell what it starts. A negative filter, never a source of behavioral proof.
pub(crate) fn check_only(program: &str, args: &[String]) -> bool {
    is_launcher(program) || tool_class(program, args).is_some_and(|class| class != CommandClass::Run)
}

/// Maximum authority of a recorded disposition. Even a current, authentic
/// binding never establishes semantic correctness or integrated acceptance.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceScope {
    CheckOnly,
    DeliveryOnly,
    NotLaunched,
    ReportOnly,
}
