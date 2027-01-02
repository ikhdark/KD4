//! What still needs a run, how the model is asked for it once, and what stays on record.

use super::project::Project;
use super::route;
use super::route::CARGO_ROUTES;
use super::route::ROUTES;
use crate::session::Session;
use crate::session::TurnContext;
use crate::tool_history::CONTEXT_ORIGIN_PREFIX;
use codex_tools::CanonicalToolResult;
use codex_verification::adapter::FileChanges;
use codex_verification::runs::Miss;
use codex_verification::runs::NotRun;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

const MISSING_BASELINE: &str =
    "This work was resumed without a complete record of the files already changed, so nobody can tell whether all of them have run.";
const CANDIDATE_CHANGED: &str =
    "a new message or another change arrived while the finished work was being checked. Check the final state again.";
const UNKNOWN_CHANGES: &str =
    "Some files that a worker changed could not be identified. Inspect the changes and any worker receipts before claiming that they work.";
const UNREADABLE: &str =
    "These changed files could not be read, so nobody can tell whether they have run as they are now:";
const UNFINISHED: &str =
    "KD4 did not finish checking in time which runs cover the changed files, so it is not established that they ran. That is no result about them.";
const CHANGED_DURING_CHECK: &str =
    "Changed or unreadable while KD4 checked which runs cover the files of this attempt, so nothing here says whether they ran as they are sealed:";

/// The first words name the notice in recorded sessions.
const ANSWER_DEFERRED: &str = "Final answer deferred: ";
const NO_RUN: &str = "no run of these changed files was seen after their last relevant edit.";
const ONLY_FAILED: &str = "KD4 could only link failed attempts to these files after their last relevant edit";
const RUN_REQUIRED: &str = concat!(
    "Run the changed behavior on a real case and look at its result, with the project's own program or with a small throwaway script in a scratch folder that uses the changed code. ",
    "Compiling, building, type checks, linters and tests do not count, and neither does a command that only loads these files or leaves them unused. ",
    "This holds a finished answer once. If the user excluded runs, or nothing you may do reaches a file, say in the answer what stays unverified and why.",
);
const WANTED_FAILURE: &str = "If one of these failures is the result that you wanted to see, say so in the answer.";
/// The first words of the record, for a client that shows it.
const NOT_RUN: &str = "No run of the changed code was seen after its last relevant edit";
const RUN_FAILED: &str = "A run KD4 linked to the changed code failed, which can be intended:";
const MAX_LISTED_FAILURES: usize = 3;
const NOT_PROVEN_BY_CHECKS: &str = "Compiling, checking or testing it does not show that it works.";

/// Behind the command that ran the earlier code.
const SAME_CALL: &str = "The same call again: run_command";
const DIRECT_ROUTE: &str = "If permitted, start the file by its plain path or use a consumer that visibly exercises it.";
const INVENTORY_SOURCE: &str = "files_without_a_run";
const INVENTORY_POINTER: &str = "/files";
/// Names cost little next to the fixed text around them, and a count helps nobody.
const INLINE_BYTES: usize = 4 * 1024;
/// A record is one line for the user.
const RECORD_BYTES: usize = 1024;
const PAGE_FILES: usize = 100;

#[derive(Debug)]
pub(crate) enum RuntimeGap {
    Uncovered(Uncovered),
    CandidateChanged,
    MissingBaseline,
    UnknownEndpoints,
    /// Changed files with the error of their last read.
    Unreadable(Vec<String>),
    /// The check took too long.
    Unfinished,
}

/// The files that a receipt seals in another state than the one that was checked.
pub(super) fn changed_during_check(files: &[String]) -> String {
    format!("{CHANGED_DURING_CHECK} {}.", listed(files, RECORD_BYTES))
}

/// How many of the names fit, at least one.
fn fitting(files: &[String], bytes: usize) -> usize {
    let mut used = 0;
    let fits = files.iter().take_while(|file| { used += file.len() + 2; used <= bytes }).count();
    fits.max(1).min(files.len())
}

fn listed(files: &[String], bytes: usize) -> String {
    let limit = fitting(files, bytes);
    let named = files.iter().take(limit).map(String::as_str).collect::<Vec<_>>().join(", ");
    match files.len().saturating_sub(limit) {
        0 => named,
        more => format!("{named} and {more} more"),
    }
}

/// Changed files that no current run covers.
#[derive(Debug)]
pub(crate) struct Uncovered {
    root: PathBuf,
    is_harness: bool,
    files: Vec<NotRun>,
    /// By open file, a run of the same content under another path.
    elsewhere: Vec<(PathBuf, String)>,
    /// False when the model was already asked for a run of all of them as they are now, also in an
    /// earlier turn of the same work, or when this turn has nothing to do with them.
    may_ask: bool,
}

/// Present once this turn asked the model for a run. The next answer is delivered
/// with whatever is still open on record.
struct Asked;

/// Present once this turn asked the model to look at a candidate that had moved on.
struct AskedToRecheck;

/// New instructions are new work, for which the model has not been asked yet.
pub(crate) fn ask_again(turn: &TurnContext) {
    turn.extension_data.remove::<Asked>();
    turn.extension_data.remove::<AskedToRecheck>();
}

impl RuntimeGap {
    /// Whether a finished answer has to wait for this gap. Only a gap that the model
    /// can act on is worth another request, and only once.
    pub(crate) fn holds_answer(&self, turn: &TurnContext) -> bool {
        match self {
            Self::Uncovered(files) => files.may_ask && turn.extension_data.get::<Asked>().is_none(),
            Self::CandidateChanged => turn.extension_data.get::<AskedToRecheck>().is_none(),
            Self::MissingBaseline | Self::UnknownEndpoints | Self::Unreadable(_) | Self::Unfinished => false,
        }
    }

    /// The request that the model is about to be shown. It uses up this turn's one of its kind.
    pub(crate) async fn ask(&self, session: &Session, turn: &TurnContext) -> String {
        match self {
            Self::Uncovered(files) => {
                turn.extension_data.insert(Asked);
                super::work(turn).record_request(files.paths()).await;
            }
            _ => { turn.extension_data.insert(AskedToRecheck); }
        }
        format!("{ANSWER_DEFERRED}{}", self.request(session, turn).await)
    }

    /// What is missing, for a receipt that does not hold anything back.
    pub(crate) async fn notice(&self, session: &Session, turn: &TurnContext) -> String {
        if self.holds_answer(turn) { self.request(session, turn).await } else { self.record() }
    }

    async fn request(&self, session: &Session, turn: &TurnContext) -> String {
        match self {
            Self::Uncovered(files) => {
                let state = if files.only_failed() { format!("{ONLY_FAILED}.") } else { NO_RUN.to_owned() };
                let nearest = files.nearest().map(|nearest| format!(" {nearest}{}", files.same_call())).unwrap_or_default();
                let elsewhere = files.elsewhere();
                let mut request = format!("{state}{nearest}{elsewhere} {RUN_REQUIRED}");
                if files.files.iter().all(|file| matches!(file.nearest, Some((_, Miss::Failed(_))))) {
                    request = format!("{request} {WANTED_FAILURE}");
                }
                if files.is_harness {
                    if !route::told(turn) {
                        request = format!("{request} {ROUTES}");
                    }
                    if let Some(installed) = route::installed(files.changes()).await {
                        request = format!("{request} {installed}");
                    }
                } else if !route::told(turn) && route::has_cargo_source(files.files.iter().map(|file| file.edit.path.as_path())) {
                    request = format!("{request} {CARGO_ROUTES}");
                }
                format!("{request}\n{}", files.inventory(session).await)
            }
            _ => self.record(),
        }
    }

    /// What the finished turn keeps, for the user and for later turns.
    pub(crate) fn record(&self) -> String {
        match self {
            Self::MissingBaseline => MISSING_BASELINE.into(),
            Self::CandidateChanged => CANDIDATE_CHANGED.into(),
            Self::UnknownEndpoints => UNKNOWN_CHANGES.into(),
            Self::Unreadable(files) => format!("{UNREADABLE} {}.", listed(files, RECORD_BYTES)),
            Self::Unfinished => UNFINISHED.into(),
            Self::Uncovered(files) => files.record(),
        }
    }
}

/// Why the newest command that runs one of the files does not count.
fn miss(command: &str, reason: Miss) -> String {
    match reason {
        Miss::Outdated => format!("`{command}` ran the code from before the last edit."),
        Miss::Failed(code) => format!("`{command}` failed with exit code {code}."),
        Miss::Refused => format!("`{command}` received an error response instead of a successful result."),
        Miss::ServerExit(code) => format!("The client returned a result, but `{command}` exited with code {code}."),
        Miss::Crashed => format!("`{command}` crashed."),
        Miss::NotBuilt => format!("`{command}` ran nothing, because its build failed."),
        Miss::Unused => format!("`{command}` was started, but nothing used it and it gave no result."),
        Miss::NoBrowser => format!("`{command}` only handed them out. The code of a page has to run in a browser."),
        Miss::Unreferenced => format!("`{command}` was built with them, but nothing in it refers to their library, so it ran none of their code."),
        Miss::Unseen => format!("It is not visible that `{command}` used them. {DIRECT_ROUTE}"),
    }
}

/// For the user, about failures that need not be mistakes, newest first.
pub(super) fn failure_notes(failures: &[(String, Miss)]) -> Option<String> {
    let (exits, failed): (Vec<_>, Vec<_>) = failures.iter().partition(|(_, reason)| matches!(reason, Miss::ServerExit(_)));
    let listed = |rows: &[&(String, Miss)]| {
        let mut text = rows.iter().take(MAX_LISTED_FAILURES).map(|(command, reason)| miss(command, *reason)).collect::<Vec<_>>();
        if let Some(more) = rows.len().checked_sub(MAX_LISTED_FAILURES).filter(|more| *more > 0) {
            text.push(format!("{more} more did too."));
        }
        text.join(" ")
    };
    let failed = (!failed.is_empty()).then(|| format!("{RUN_FAILED} {}", listed(&failed)));
    let exits = (!exits.is_empty()).then(|| listed(&exits));
    failed.into_iter().chain(exits).reduce(|notes, next| format!("{notes} {next}"))
}

/// Not a run of this file: what lies beside it can change what it does.
fn ran_elsewhere(name: &str, other: &str, command: &str) -> String {
    format!("`{command}` ran the same content at {other}, which does not count for {name}, because the same file can behave differently next to other files.")
}

/// As the model and the user read it: from the root of the project, if it lies there.
pub(super) fn name(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/")
}

impl Uncovered {
    pub(super) fn new(
        project: &Project, files: Vec<NotRun>, elsewhere: &BTreeMap<PathBuf, (PathBuf, String)>, may_ask: bool,
    ) -> Self {
        let root = project.root().to_path_buf();
        let elsewhere = files.iter().filter_map(|file| {
            let path = &file.edit.path;
            let (other, command) = elsewhere.get(path)?;
            Some((path.clone(), ran_elsewhere(&name(&root, path), &name(&root, other), command)))
        }).collect();
        Self { root, is_harness: project.is_harness(), files, elsewhere, may_ask }
    }

    /// Those that are not among these paths, if any is left.
    pub(super) fn without(mut self, paths: &BTreeSet<PathBuf>) -> Option<Self> {
        self.files.retain(|file| !paths.contains(&file.edit.path));
        self.elsewhere.retain(|(path, _)| !paths.contains(path));
        (!self.files.is_empty()).then_some(self)
    }

    fn paths(&self) -> Vec<PathBuf> {
        self.files.iter().map(|file| file.edit.path.clone()).collect()
    }

    fn changes(&self) -> FileChanges {
        let named = |deleted: bool| {
            let files = self.files.iter().filter(move |file| file.edit.deleted == deleted);
            files.map(|file| file.edit.path.clone()).collect()
        };
        FileChanges { changed: named(false), removed: named(true) }
    }

    fn names(&self, deleted: bool) -> Vec<String> {
        let files = self.files.iter().filter(|file| file.edit.deleted == deleted);
        files.map(|file| name(&self.root, &file.edit.path)).collect()
    }

    /// One of them is enough to say where to look.
    fn elsewhere(&self) -> String {
        self.elsewhere.first().map(|(_, run)| format!(" {run}")).unwrap_or_default()
    }

    fn only_failed(&self) -> bool {
        self.files.iter().all(|file| matches!(file.nearest, Some((_, Miss::Failed(_) | Miss::Crashed | Miss::Refused | Miss::NotBuilt))))
    }

    fn nearest(&self) -> Option<String> {
        self.files.iter().find_map(|file| file.nearest.as_ref()).map(|(command, reason)| miss(command, *reason))
    }

    /// The complete call behind the text of `nearest`, which is shortened. KD4 does not start it
    /// itself: an earlier permission does not cover the changed code.
    fn same_call(&self) -> String {
        let nearest = self.files.iter().find(|file| file.nearest.is_some());
        let call = nearest.filter(|file| matches!(file.nearest, Some((_, Miss::Outdated)))).and_then(|file| file.again.as_ref());
        call.map(|call| format!(" {SAME_CALL}({call}).")).unwrap_or_default()
    }

    /// The files and the nearest run in one short text.
    pub(crate) fn record(&self) -> String {
        let files = [self.names(false), self.names(true)].concat();
        let named = listed(&files, RECORD_BYTES);
        let nearest = self.nearest().map(|nearest| format!(" {nearest}")).unwrap_or_default();
        let state = if self.only_failed() { ONLY_FAILED } else { NOT_RUN };
        format!("{state}: {named}.{nearest}{} {NOT_PROVEN_BY_CHECKS}", self.elsewhere())
    }

    /// The files by name. A longer list is kept whole and can be read in pages.
    pub(crate) async fn inventory(&self, session: &Session) -> Value {
        let (changed, removed) = (self.names(false), self.names(true));
        let shown = fitting(&changed, INLINE_BYTES);
        let left = INLINE_BYTES.saturating_sub(changed.iter().take(shown).map(|name| name.len() + 2).sum());
        let shown_removed = if shown == changed.len() { fitting(&removed, left) } else { 0 };
        let mut view = json!({
            "folder": self.root.to_string_lossy(),
            "changed": changed[..shown],
            "removed": removed[..shown_removed],
        });
        let not_shown = changed.len() + removed.len() - shown - shown_removed;
        if not_shown == 0 {
            return view;
        }
        view["not_shown"] = json!(not_shown);
        let rows = |paths: Vec<String>, change: &'static str| {
            paths.into_iter().map(move |path| json!({"path": path, "change": change}))
        };
        let all = CanonicalToolResult::json(json!({
            "files": rows(changed, "changed").chain(rows(removed, "removed")).collect::<Vec<_>>(),
        }));
        let origin = format!("{CONTEXT_ORIGIN_PREFIX}{INVENTORY_SOURCE}");
        // Without the stored list the count above still says that it is incomplete.
        if let Ok(artifact_id) = session.retain_exact_source(&origin, &all).await {
            view["recovery"] = codex_tool_artifacts::recovery_recipe(&artifact_id, [json!({
                "kind": "structured", "format": "json",
                "pointer": INVENTORY_POINTER, "max_rows": PAGE_FILES,
            })]);
        }
        view
    }
}
