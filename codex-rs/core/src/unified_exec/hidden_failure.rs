//! Reads from Windows' job reports which failures inside of a finished script its exit code hides.

use codex_command_analysis::command_search::RanProgram;
use codex_command_analysis::command_search::hidden_failures;

use super::process::UnifiedExecProcess;

/// Does not wait for reports that are still on their way, because a missing one only costs this hint.
pub(super) fn notice(process: &UnifiedExecProcess, exit: i32) -> Option<String> {
    let programs = process.programs()?.listed();
    let ran = programs.iter().map(|program| RanProgram {
        id: program.details.id,
        parent: program.details.parent,
        image: program.details.image.as_path(),
        exit: program.end.map(|(_, code)| code),
    }).collect::<Vec<_>>();
    hidden_failures(&ran, exit)
}