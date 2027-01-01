//! How changed KD4 files can be run, cheapest way first. Said early and once per turn, so
//! that the model does not learn it from a held answer.

use super::TurnContext;
use super::behavior::Required;
use crate::tools::context::SharedTurnDiffTracker;
use codex_verification::adapter::FileChanges;
use codex_verification::workload::Installed;
use std::collections::BTreeSet;

const CODE_CHANGED: &str =
    "This turn changed KD4 program code. Plan the necessary runs for after the last relevant edit, not a build after every edit. ";

pub(super) const ROUTES: &str = concat!(
    "Cheapest ways to run KD4 code: ",
    "(1) One small program under .local/scratch that depends on the changed crate by path, started with cargo run. ",
    "Keep this package and its --target-dir for the whole task and put every case in it. Never copy KD4 source into it. ",
    "(2) For whole turns, build codex-cli and codex-code-mode-host together once after the last relevant edit. ",
    "Use `codex.exe debug run-turn` for offline behavior with scripted replies; see /workflows/prototypes/offline_turn. ",
    "(3) For live model behavior, run that CLI and host directly with `codex.exe exec --json` in an isolated workspace and authorized home. ",
    "Give it a bounded task that reaches the changed path and inspect the provider response and downstream outcome.",
);

const INSTALLED_IS_CURRENT: &str =
    "The installed KD4 was already built from the current content of every changed file that belongs to a KD4 program, so running it needs no build:";
const CONTAINED_ONCE_BUILT: &str = "The installed KD4 is older than these changes. The program that contains them once built:";

/// Present once this turn was told.
struct Told;

/// The notice came early in this same turn, so a held answer need not repeat it.
pub(super) fn told(turn: &TurnContext) -> bool {
    turn.extension_data.get::<Told>().is_some()
}

/// The routes, at the first request after this turn itself changed KD4 program code.
pub(crate) async fn first_run_route(turn: &TurnContext, tracker: &SharedTurnDiffTracker) -> Option<String> {
    let project = super::project(turn);
    if turn.session_source.is_non_root_agent()
        || !project.is_harness()
        || turn.extension_data.get::<Told>().is_some()
    {
        return None;
    }
    let required = Required::observe(&*tracker.lock().await);
    let files = required.into_files(&project).await;
    if !tracker.lock().await.edited_any(&files) {
        return None;
    }
    turn.extension_data.insert(Told);
    let installed = installed(files).await.map(|installed| format!(" {installed}")).unwrap_or_default();
    Some(format!("{CODE_CHANGED}{ROUTES}{installed}"))
}

/// What the running KD4 build has to do with these files, if its receipt says so.
pub(super) async fn installed(files: FileChanges) -> Option<String> {
    // Reads the receipt, the program's dependency list and every changed file.
    tokio::task::spawn_blocking(move || {
        let program = std::env::current_exe().ok()?;
        let installed = Installed::beside(&program, || false)?;
        let mut names = BTreeSet::new();
        let mut current = true;
        for path in files.changed.iter().chain(&files.removed) {
            let mut owners = installed.programs_of(path).peekable();
            if owners.peek().is_none() {
                continue;
            }
            names.extend(owners);
            current &= match std::fs::read(path) {
                Ok(content) => installed.contains(path, &crate::tool_history::sha256(&content)),
                Err(_) => files.removed.contains(path) && !installed.lists(path),
            };
        }
        let names = names.into_iter().collect::<Vec<_>>().join(", ");
        let folder = program.parent()?.display();
        match current {
            _ if names.is_empty() => None,
            true => Some(format!("{INSTALLED_IS_CURRENT} {names} in {folder}.")),
            false => Some(format!("{CONTAINED_ONCE_BUILT} {names}.")),
        }
    })
    .await
    .ok()
    .flatten()
}
