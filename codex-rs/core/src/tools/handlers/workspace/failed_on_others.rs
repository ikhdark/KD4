//! Owns which failed builds, checks and tests stopped at source that somebody else changed last.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::SystemTime;

use codex_code_mode::CHECKOUT_EDITS_TIMEOUT_MS;
use codex_command_analysis::error_locations::ErrorLocation;
use codex_command_analysis::error_locations::error_locations;
use codex_shell_command::launch::CommandClass;
use codex_shell_command::launch::LaunchContents;
use serde_json::Value;
use serde_json::json;
use tokio::time::Instant;

use super::edits_during_run::Current;
use super::edits_during_run::current;
use super::ledger::Content;
use super::ledger::IN_PROGRESS;
use super::ledger::Recent;
use super::ledger::key;
use super::other_sessions::Checkout;
use super::other_sessions::EditStatus;
use super::other_sessions::seconds_since;
use crate::context::AdditionalContextUserFragment;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

/// The errors of a failed run are at its end.
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const MAX_PENDING: usize = 16;
const MAX_FILES: usize = 8;
const MAX_PARENT_FOLDERS: usize = 4;
const LIMIT: Duration = Duration::from_secs(2);
const CARGO_MANIFEST: &str = "Cargo.toml";
const MANIFESTS: [&str; 5] = [CARGO_MANIFEST, "package.json", "pyproject.toml", "go.mod", "CMakeLists.txt"];

const NOTE: &str = concat!(
    "The failure names or depends on these files, and another session or agent changed them last. ",
    "That does not establish the cause: if the error is in your code, or your code has to follow their change, fix your code now. ",
    "Do not finish or revert their change. ",
    "If a row has wait, they changed that project less than 90 seconds ago and may not be finished: ",
    "call tools.manage_process with it once, then run the command again, and meanwhile do what does not depend on it. ",
    "changed_since_failure means that the file is different now: run the command again. ",
    "Otherwise a rerun on unchanged source fails again.",
);

#[derive(Clone)]
struct Launched {
    command: String,
    cwd: PathBuf,
    /// The folders that a path in its output can start from.
    bases: Vec<PathBuf>,
}

#[derive(Clone)]
struct Failed {
    call_id: String,
    launched: Launched,
    ended: SystemTime,
    locations: Vec<ErrorLocation>,
}

/// A file and what an edit left in it.
type EditId = (String, Content);

/// Kept for the session: a run can end after the turn that launched it.
#[derive(Default)]
struct Runs(Mutex<State>);

#[derive(Default)]
struct State {
    running: BTreeMap<String, Launched>,
    failed: Vec<Failed>,
    /// The edits that a notice has named. To wait again for the same one would not help.
    reported: BTreeSet<EditId>,
}

impl Runs {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Remembers a command that compiles, checks or runs code of the project.
pub(crate) fn launching(session: &Session, call_id: &str, command: &str, cwd: &Path, contents: &LaunchContents) {
    let uses_code = |class: CommandClass| class.is_check() || class == CommandClass::Run;
    if contents.commands.iter().any(|command| uses_code(command.class)) {
        session.session_extension_data().get_or_init(Runs::default).lock().running.insert(
            call_id.to_owned(),
            Launched {
                command: crate::unified_exec::process_inventory::command_preview(command),
                cwd: cwd.to_owned(),
                bases: bases(contents, cwd),
            },
        );
    }
}

/// Programs print paths relative to where they run, but Cargo to the workspace of the manifest it reads.
fn bases(contents: &LaunchContents, cwd: &Path) -> Vec<PathBuf> {
    let mut bases = Vec::new();
    for command in &contents.commands {
        let directory = command.place.directory(cwd);
        let manifest = command.argv.iter().enumerate().find_map(|(index, argument)| {
            let value = argument.strip_prefix("--manifest-path")?;
            value.strip_prefix('=').or_else(|| command.argv.get(index + 1).map(String::as_str))
        });
        let start = manifest.map_or_else(|| directory.clone(), |manifest| directory.join(manifest));
        // The workspace can be any folder above the manifest. The nearest one that has the file counts.
        bases.extend(std::iter::once(directory).filter(|_| manifest.is_none()));
        bases.extend(start.ancestors().skip(1).take(MAX_PARENT_FOLDERS).map(Path::to_path_buf));
    }
    bases.push(cwd.to_owned());
    let mut seen = BTreeSet::new();
    bases.retain(|base| seen.insert(base.clone()));
    bases
}

/// A launch that was refused or did not start has no end.
pub(crate) fn not_started(session: &Session, call_id: &str) {
    if let Some(runs) = session.session_extension_data().get::<Runs>() {
        runs.lock().running.remove(call_id);
    }
}

/// `failure` is the output of a run that ended with a failure of its own.
pub(crate) async fn ended(session: &Session, call_id: &str, failure: Option<&[u8]>) {
    let Some(runs) = session.session_extension_data().get::<Runs>() else { return };
    let Some(launched) = runs.lock().running.remove(call_id) else { return };
    let Some(output) = failure else { return };
    let output = output[output.len().saturating_sub(MAX_OUTPUT_BYTES)..].to_vec();
    let locations = tokio::task::spawn_blocking(move || {
        error_locations(&crate::tools::context::strip_ansi_sequences(&String::from_utf8_lossy(&output)))
    }).await.unwrap_or_default();
    let mut state = runs.lock();
    if !locations.is_empty() && state.failed.len() < MAX_PENDING {
        state.failed.push(Failed { call_id: call_id.to_owned(), launched, ended: SystemTime::now(), locations });
    }
}

/// What the model is told about failed runs.
pub(crate) struct Notice {
    pub(crate) value: Value,
    /// The calls and files that it is about.
    covers: BTreeSet<(String, PathBuf)>,
}

impl Notice {
    /// Whether it already says that the file changed, and what to do about this run.
    pub(crate) fn covers(&self, call_id: &str, path: &str) -> bool {
        self.covers.contains(&(call_id.to_owned(), PathBuf::from(path)))
    }
}

/// What the notice says about one run.
struct Row {
    value: Value,
    call_id: String,
    edits: Vec<(EditId, PathBuf)>,
}

/// The failed runs that ended since the last call and stopped at the work of somebody else.
pub(crate) async fn take_notice(session: &Session, turn: &TurnContext) -> Option<Notice> {
    let runs = session.session_extension_data().get::<Runs>()?;
    let (failed, mut reported) = {
        let state = runs.lock();
        (state.failed.clone(), state.reported.clone())
    };
    if failed.is_empty() {
        return None;
    }
    let deadline = Instant::now() + LIMIT;
    let mut rows = Vec::new();
    for run in &failed {
        let Ok(row) = tokio::time::timeout_at(deadline, run.row(session, turn, &mut reported)).await else {
            tracing::warn!("comparing failed runs with edits by others exceeded its time limit");
            break;
        };
        rows.extend(row);
    }
    let total = rows.len();
    let value = loop {
        let values = rows.iter().map(|row: &Row| &row.value).collect::<Vec<_>>();
        let value = json!({"failed_runs": values, "omitted": total - rows.len(), "note": NOTE});
        if rows.is_empty() || !AdditionalContextUserFragment::value_requires_recovery(&value.to_string()) {
            break value;
        }
        rows.pop();
    };
    // Only now: a request that was cancelled before this leaves them for the next one.
    let mut state = runs.lock();
    state.failed.retain(|run| !failed.iter().any(|seen| seen.call_id == run.call_id));
    if rows.is_empty() {
        return None;
    }
    let mut covers = BTreeSet::new();
    for Row { call_id, edits, .. } in rows {
        for (id, path) in edits {
            state.reported.insert(id);
            covers.insert((call_id.clone(), path));
        }
    }
    Some(Notice { value, covers })
}

impl Failed {
    async fn row(&self, session: &Session, turn: &TurnContext, reported: &mut BTreeSet<EditId>) -> Option<Row> {
        let checkout = Checkout::of(session, turn, &self.launched.cwd).await?;
        let mut edits = checkout.edits(self.ended.checked_sub(IN_PROGRESS)?).await?;
        if edits.iter().all(|edit| checkout.is_own(edit)) {
            return None;
        }
        // The newest edit of each file tells who left it as it is.
        let mut seen = BTreeSet::new();
        edits.retain(|edit| seen.insert(edit.key.clone()));
        let (locations, bases) = (self.locations.clone(), self.launched.bases.clone());
        let named = tokio::task::spawn_blocking(move || named(&locations, &bases, edits)).await.ok()?;
        let (own, others) = named.into_iter().partition::<Vec<_>, _>(|named| checkout.is_own(&named.edit));
        let (mut files, mut projects, mut ids) = (Vec::new(), BTreeSet::new(), Vec::new());
        for Named { edit, line, project } in others {
            let id = (edit.key.clone(), edit.content.clone());
            if files.len() == MAX_FILES || !reported.insert(id.clone()) {
                continue;
            }
            let mut file = json!({
                "path": checkout.relative(&edit.path),
                "changed_seconds_ago": seconds_since(edit.at), "by": checkout.author(session, &edit).await,
            });
            if let Some(line) = line {
                file["line"] = line.into();
            }
            if edit.at > self.ended {
                file["changed_since_failure"] = true.into();
            }
            files.push(file);
            projects.insert(project);
            ids.push((id, edit.path));
        }
        if files.is_empty() {
            return None;
        }
        let projects = projects.into_iter().collect::<Vec<_>>();
        let mut value = json!({"call_id": self.call_id, "command": self.launched.command, "files": files});
        if !own.is_empty() {
            value["also_named_but_yours"] = own.iter().take(MAX_FILES)
                .map(|named| json!(checkout.relative(&named.edit.path))).collect();
        }
        if checkout.look(&projects).await.is_some_and(|look| look.status() == EditStatus::Active) {
            value["wait"] = json!({
                "operation": "wait",
                "arguments": {"checkout_edits": "wait", "paths": projects, "timeout_ms": CHECKOUT_EDITS_TIMEOUT_MS},
            });
        }
        Some(Row { value, call_id: self.call_id.clone(), edits: ids })
    }
}

/// The newest edit of a file that an error names.
struct Named {
    edit: Recent,
    line: Option<u32>,
    /// The folder that a build tool treats as one project with the file.
    project: PathBuf,
}

/// In the order in which the errors name them.
fn named(locations: &[ErrorLocation], bases: &[PathBuf], mut edits: Vec<Recent>) -> Vec<Named> {
    let mut named = Vec::new();
    for ErrorLocation { path, line } in locations {
        // The first folder below which the file exists, or below which an edit has deleted it.
        let found = bases.iter().map(|base| base.join(path)).find_map(|path| {
            let wanted = key(&path);
            let edited = edits.iter().position(|edit| edit.key == wanted);
            (edited.is_some() || path.is_file()).then_some((edited, wanted))
        });
        let Some((edited, wanted)) = found else { continue };
        let of_lock = |edit: &mut Recent| {
            line.is_none() && edit.path.file_name().is_some_and(|name| name.eq_ignore_ascii_case(CARGO_MANIFEST))
                && Path::new(&wanted).parent().is_some_and(|folder| Path::new(&edit.key).starts_with(folder))
        };
        let concerned = match edited {
            Some(index) => vec![edits.remove(index)],
            // A lock file is outdated because of a manifest that it covers.
            None => edits.extract_if(.., of_lock).collect(),
        };
        // Otherwise somebody has changed it since whom nobody recorded.
        named.extend(concerned.into_iter().filter(is_current).map(|edit| {
            let project = project(&edit.path);
            Named { edit, line: *line, project }
        }));
    }
    named
}

fn is_current(edit: &Recent) -> bool {
    match current(&edit.path) {
        Current::Digest(digest) => edit.content.as_ref() == Some(&digest),
        Current::Missing => edit.content.is_none(),
        Current::Unknown => false,
    }
}

fn project(path: &Path) -> PathBuf {
    path.ancestors().skip(1)
        .find(|folder| MANIFESTS.iter().any(|manifest| folder.join(manifest).is_file()))
        .or(path.parent()).unwrap_or(path).to_path_buf()
}
