//! How changed code can be run, cheapest way first. Said early and once per turn, so that the
//! model does not learn it from a held answer.

use super::TurnContext;
use super::behavior::Required;
use crate::tools::context::SharedTurnDiffTracker;
use codex_verification::adapter::FileChanges;
use codex_verification::runs::package_above;
use codex_verification::workload::Installed;
use std::collections::BTreeSet;
use std::path::Path;

const KD4_CHANGED: &str = "This turn changed KD4 program code.";
const RUST_CHANGED: &str = "This turn changed Rust code.";
const WHEN_TO_RUN: &str =
    "Plan the necessary runs for after the last relevant edit, not a build after every edit.";

pub(super) const ROUTES: &str = concat!(
    "Cheapest ways to run KD4 code: ",
    "(1) One small program under .local/scratch that depends on the changed crate by path, started with cargo run. ",
    "Keep this package and its --target-dir for the whole task and put every case in it. Never copy KD4 source into it. ",
    "(2) For whole turns, build codex-cli and codex-code-mode-host together once after the last relevant edit. ",
    "Use `codex.exe debug run-turn` for offline behavior with scripted replies; see /workflows/prototypes/offline_turn. ",
    "(3) For live model behavior, run that CLI and host directly with `codex.exe exec --json` in an isolated workspace and authorized home. ",
    "Give it a bounded task that reaches the changed path and inspect the provider response and downstream outcome.",
);

/// For other Cargo projects, and for the workers on KD4, which do not each build the whole of it.
pub(super) const CARGO_ROUTES: &str = concat!(
    "Cheapest ways to run it, always through Cargo: rustc with --extern arguments written by hand misses build scripts, proc macros and the crates behind the ones you name. ",
    "(1) cargo run, where a program of the workspace reaches the change. ",
    "(2) One small package in a scratch folder outside the source tree, with an empty [workspace] table, the changed crate as a path dependency and any [patch] sections of its workspace with their paths adjusted. ",
    "Copy that workspace's Cargo.lock beside it and start it with cargo run --offline --manifest-path. ",
    "Keep this package and its --target-dir for the whole task and put every case in it. Never copy the source into it. ",
    "(3) A private module is reached through public code that uses it. ",
    "Only where that needs most of the application, let the package compile the real file with #[path] and list the crates that the file uses.",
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

/// Whether Cargo builds one of these files.
pub(super) fn has_cargo_source<'a>(files: impl IntoIterator<Item = &'a Path>) -> bool {
    files.into_iter().any(|file| {
        file.extension().is_some_and(|extension| extension == "rs") && package_above(file).is_some()
    })
}

/// The routes, at the first request after this turn itself changed code that they are about.
pub(crate) async fn first_run_route(turn: &TurnContext, tracker: &SharedTurnDiffTracker) -> Option<String> {
    if turn.extension_data.get::<Told>().is_some() {
        return None;
    }
    let project = super::project(turn);
    let runs_whole_harness = project.is_harness() && !turn.session_source.is_non_root_agent();
    let required = Required::observe(&*tracker.lock().await);
    // Cheaper than reading the files at every request of a project without Cargo.
    if !runs_whole_harness && !has_cargo_source(required.paths()) {
        return None;
    }
    let files = required.into_files(&project).await;
    if !tracker.lock().await.edited_any(&files) {
        return None;
    }
    if runs_whole_harness {
        turn.extension_data.insert(Told);
        crate::session::topic_guides::note_offline_turn(turn);
        let installed = installed(files).await.map(|installed| format!(" {installed}")).unwrap_or_default();
        return Some(format!("{KD4_CHANGED} {WHEN_TO_RUN} {ROUTES}{installed}"));
    }
    has_cargo_source(files.changed.iter().chain(&files.removed).map(AsRef::as_ref)).then(|| {
        turn.extension_data.insert(Told);
        format!("{RUST_CHANGED} {WHEN_TO_RUN} {CARGO_ROUTES}")
    })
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
