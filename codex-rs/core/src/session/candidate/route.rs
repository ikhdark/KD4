//! How changed KD4 files can be run, cheapest way first. Said early and once per turn, so
//! that the model does not learn it from a held answer.

use super::TurnContext;
use super::behavior::Required;
use crate::tools::context::SharedTurnDiffTracker;
use codex_verification::adapter::FileChanges;
use codex_verification::workload::Installed;
use std::collections::BTreeSet;

const CODE_CHANGED: &str = concat!(
    "This turn changed KD4 program code. Plan one run of it for after the last edit, within the validation policy. Do not build after every edit. ",
    "If no authorized route reaches a change, say in the answer what stays unverified and why.",
);

pub(super) const ROUTES: &str = concat!(
    "Use verify_feature with a case that reaches the changed behavior. One run covers every changed file that its program was built from. ",
    "Take the cheapest route that reaches the change: ",
    "(1) A program that was already built from the current files, such as the installed KD4, needs no build. ",
    "(2) For a crate whose changed behavior can be called from outside, write one small program under .local/scratch that depends on that crate by path. ",
    "Keep this package and its --target-dir for the whole task, put every case in it, and build it after the last edit. ",
    "(3) Otherwise build the real program once, after the last edit. Its `debug run-turn` command runs a whole turn offline with scripted model replies; see /workflows/prototypes/offline_turn. ",
    "Never copy harness source into a scratch program. A missing run is not by itself a request to rebuild KD4. ",
    "Set workdir to .local/scratch/ or a KDB or KDR project directory.",
);

const INSTALLED_IS_CURRENT: &str =
    "The installed KD4 was already built from the current content of every changed file that belongs to a KD4 program. Use the program that contains the changed behavior as target and omit build:";
const CONTAINED_ONCE_BUILT: &str = "The installed KD4 is older than these changes. The program that contains them once built:";

/// Present once this turn was told.
struct Told;

/// The routes, at the first request after this turn itself changed KD4 program code.
pub(crate) async fn first_run_route(turn: &TurnContext, tracker: &SharedTurnDiffTracker) -> Option<String> {
    if turn.session_source.is_non_root_agent()
        || !super::requires_runtime(turn)
        || turn.extension_data.get::<Told>().is_some()
    {
        return None;
    }
    let files = {
        let tracker = tracker.lock().await;
        let files = Required::observe(&tracker, turn).into_files();
        tracker.edited_any(&files).then_some(files)?
    };
    turn.extension_data.insert(Told);
    let installed = installed(files).await.map(|installed| format!(" {installed}")).unwrap_or_default();
    Some(format!("{CODE_CHANGED} {ROUTES}{installed} {}", codex_code_mode::VERIFY_FEATURE_GUIDANCE))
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
