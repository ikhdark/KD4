//! Owns when the host checks that the Rust sources declare every name they use, and how it says so.
//!
//! A patch and a failed build start the check by themselves. It never holds a patch, a command or an
//! answer back: when the time is not enough, nothing is said. What it reports is open work that stays
//! true for every session in the checkout until somebody declares the name or stops using it.

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::Instant;

use codex_apply_patch::AppliedPatchDelta;
use codex_protocol::models::ResponseItem;
use codex_source_graph::Cause;
use codex_source_graph::SourceGraph;
use codex_source_graph::Unavailable;
use codex_source_graph::causes;
use codex_source_graph::has_read;
use codex_source_graph::names_alike;
use codex_utils_path_uri::PathUri;
use serde_json::Value;
use serde_json::json;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::context::AdditionalContextUserFragment;
use crate::session::session::Session;

/// The kind of the patch diagnostic, and the key of the notice after a failed build.
pub(crate) const UNRESOLVED_NAMES: &str = "unresolved_names";
const MANIFEST: &str = "Cargo.toml";

const AFTER_PATCH: &str =
    "After this patch, these names are used without a declaration or left out where all are required, so the packages that hold them cannot compile. Finish the edits that declare them, or follow the change where they are used.";
const AFTER_BUILD: &str = concat!(
    "The build failed. In the sources as they are now, these names are used without a declaration or left out where all are required, including in packages that this build did not reach. ",
    "Settle all of them before you build again. To settle one can reveal others that depended on it. Another session may still be adding one that you did not remove: do not add it a second time. ",
    "Errors in types, borrows, traits, method calls and macro output are not part of this list. ",
    "KD4 checks again before the next build.",
);

const PATCH_BUDGET: Duration = Duration::from_secs(3);
const NOTICE_BUDGET: Duration = Duration::from_secs(3);
/// Only reads ahead. Nothing waits for it.
const WARM_BUDGET: Duration = Duration::from_secs(20);
const MAX_PATCH_CAUSES: usize = 5;
/// A patch result shows all of its advisories in 2,048 bytes.
const MAX_PATCH_BYTES: usize = 1_500;
const MAX_BUILD_CAUSES: usize = 24;
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
/// How often a notice that ran out of time is tried again.
const MAX_ATTEMPTS: u8 = 2;

/// Readers share what they read, so two at once would only do the same work twice.
static READER: Semaphore = Semaphore::const_new(1);

pub(crate) enum Failure {
    Unavailable(Unavailable),
    Worker,
}

/// Run a question on the graph of the workspace around a directory, within the budget.
pub(crate) async fn ask<T: Send + 'static>(
    directory: PathBuf,
    budget: Duration,
    question: impl FnOnce(&SourceGraph, Duration) -> Option<T> + Send + 'static,
) -> Result<T, Failure> {
    let deadline = Instant::now() + budget;
    let permit = tokio::time::timeout(budget, READER.acquire()).await
        .map_err(|_| Failure::Unavailable(Unavailable::OutOfTime))?
        .map_err(|_| Failure::Worker)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let left = || deadline.saturating_duration_since(Instant::now());
        let graph = SourceGraph::read(&directory, left()).map_err(Failure::Unavailable)?;
        question(&graph, left()).ok_or(Failure::Unavailable(Unavailable::OutOfTime))
    }).await.map_err(|_| Failure::Worker)?
}

struct Missing {
    workspace: PathBuf,
    causes: Vec<Cause>,
}

async fn missing(directory: PathBuf, budget: Duration) -> Option<Missing> {
    let asked = ask(directory, budget, |graph, left| {
        Some(Missing { workspace: graph.root().to_path_buf(), causes: causes(graph.unresolved(left)?) })
    }).await;
    match asked {
        Ok(missing) => Some(missing),
        Err(Failure::Unavailable(reason)) => {
            tracing::debug!(?reason, "unresolved names were not checked");
            None
        }
        Err(Failure::Worker) => {
            tracing::warn!("the check for unresolved names failed");
            None
        }
    }
}

fn is_rust_input(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("rs"))
        || is_manifest(path)
}

fn is_manifest(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name.eq_ignore_ascii_case(MANIFEST))
}

/// The edited files that can change which names are declared.
fn rust_inputs(edited: &[PathUri]) -> Vec<PathBuf> {
    edited.iter().filter_map(|path| path.to_abs_path().ok()).map(|path| path.as_path().to_path_buf())
        .filter(|path| is_rust_input(path)).collect()
}

fn folder(path: &Path) -> PathBuf {
    path.parent().unwrap_or(path).to_path_buf()
}

/// The text of each Rust input before and after a patch. None is a file that does not exist.
pub(crate) type RustEdits = BTreeMap<PathBuf, (Option<String>, Option<String>)>;

pub(crate) fn rust_edits(delta: &AppliedPatchDelta) -> RustEdits {
    let mut edits = RustEdits::new();
    for endpoint in delta.changes().iter().flat_map(|change| change.endpoints().source_first()) {
        if is_rust_input(endpoint.path) {
            // Later hunks of one patch continue from the earlier ones.
            let edit = edits.entry(endpoint.path.to_path_buf()).or_insert_with(|| (endpoint.before.map(str::to_owned), None));
            edit.1 = endpoint.after.map(str::to_owned);
        }
    }
    edits
}

/// Whether the edits can change which names are declared or used. A manifest can, and so can a file that
/// came or went. Parses the texts, so call it on a blocking thread.
fn changes_names(edits: &RustEdits) -> bool {
    edits.iter().any(|(path, texts)| match texts {
        (Some(before), Some(after)) if !is_manifest(path) => !names_alike(before, after),
        _ => true,
    })
}

/// Read the sources while the first patch to a workspace is still being applied. Only that read is long enough for the
/// check after the patch to run out of time. Later ones are short, and most patches need none.
pub(crate) fn prepare(edited: &[PathUri]) {
    if let Some(directory) = rust_inputs(edited).first().map(|path| folder(path)).filter(|directory| !has_read(directory)) {
        warm(directory);
    }
}

/// Read the sources ahead of a question that follows.
fn warm(directory: PathBuf) {
    // A reader that is at work already leaves the same behind. Another one would only make the next check wait.
    if READER.available_permits() > 0 {
        tokio::spawn(ask(directory, WARM_BUDGET, |_, _| Some(())));
    }
}

/// What the edited files use without a declaration, or no longer declare for others. Call it after the patch has
/// released its workspace lease: other sessions wait for that.
/// Without a change of names it can only repeat itself, which it does until the last answer was that nothing is missing.
pub(crate) async fn after_patch(session: &Session, edited: &[PathUri], edits: RustEdits, cancellation: &CancellationToken) -> Option<Value> {
    let edited = rust_inputs(edited);
    let builds = session.session_extension_data().get_or_init(Builds::default);
    if edited.is_empty() {
        return None;
    }
    let is_unsettled = builds.lock().is_unsettled;
    if !is_unsettled && !tokio::task::spawn_blocking(move || changes_names(&edits)).await.unwrap_or(true) {
        return None;
    }
    // Until there is an answer, which a cancellation or too little time can prevent.
    builds.lock().is_unsettled = true;
    let missing = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return None,
        missing = missing(folder(edited.first()?), PATCH_BUDGET) => missing?,
    };
    let is_edited = |file: &String| {
        let file = crate::tool_history::source_path_key(&missing.workspace.join(file));
        edited.iter().any(|path| crate::tool_history::source_path_key(path) == file)
    };
    let (own, others): (Vec<_>, Vec<_>) = missing.causes.iter()
        .partition(|cause| cause.declares.iter().chain(&cause.files).any(is_edited));
    builds.lock().is_unsettled = !own.is_empty();
    if own.is_empty() {
        return None;
    }
    let row = |shown: &[&Cause]| json!({
        "kind": UNRESOLVED_NAMES, "workspace": missing.workspace, "missing": shown,
        "omitted": own.len() - shown.len(), "elsewhere": others.len(), "note": AFTER_PATCH,
    });
    let fits = |count: &usize| row(&own[..*count]).to_string().len() <= MAX_PATCH_BYTES;
    let count = (1..=own.len().min(MAX_PATCH_CAUSES)).rev().find(fits).unwrap_or(1);
    builds.lock().reported = (count == missing.causes.len()).then(|| json!(missing.causes));
    Some(row(&own[..count]))
}

/// What a session was told, and its last failed build until the next request reports on it.
#[derive(Default)]
struct Builds(Mutex<State>);

#[derive(Default)]
struct State {
    /// The list for which a build was held once. The same build may then start.
    held: Option<Value>,
    failed: Option<Failed>,
    /// The causes that the last patch or notice listed in full. The same list again would add nothing.
    reported: Option<Value>,
    /// The last check after a patch found names undeclared in the edited files, or gave no answer.
    is_unsettled: bool,
}

struct Failed {
    directory: PathBuf,
    attempts: u8,
}

impl Builds {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

const BEFORE_BUILD: &str =
    "Not started: these names are still used without a declaration or left out where all are required, so this build would fail. Settle them first. If another session is adding them, send the same build again and it starts.";

/// Why a build of this folder would certainly fail, once for each list of names. Asks only after
/// a patch or a build has left such names.
pub(crate) async fn before_build(session: &Session, directory: &Path) -> Option<Value> {
    let builds = session.session_extension_data().get::<Builds>()?;
    {
        let state = builds.lock();
        let open = state.reported.as_ref()?;
        if open.as_array().is_none_or(Vec::is_empty) || state.held.as_ref() == Some(open) {
            return None;
        }
    }
    let missing = missing(directory.to_path_buf(), PATCH_BUDGET).await?;
    let causes = json!(missing.causes);
    let mut state = builds.lock();
    state.reported = Some(causes.clone());
    if missing.causes.is_empty() || state.held.as_ref() == Some(&causes) {
        return None;
    }
    state.held = Some(causes);
    let shown = missing.causes.iter().take(MAX_BUILD_CAUSES).collect::<Vec<_>>();
    Some(json!({
        "kind": UNRESOLVED_NAMES, "workspace": missing.workspace, "missing": shown,
        "omitted": missing.causes.len() - shown.len(), "note": BEFORE_BUILD,
    }))
}

/// Remember a command that failed because Rust code did not compile.
pub(crate) fn command_ended(session: &Session, command: &[String], cwd: &PathUri, exit_code: Option<i32>, output: &[u8]) {
    if exit_code.is_none_or(|code| code == 0) {
        return;
    }
    let output = String::from_utf8_lossy(&output[output.len().saturating_sub(MAX_OUTPUT_BYTES)..]);
    if !output.contains("could not compile `") && !output.contains("error[E0") {
        return;
    }
    let Some(directory) = cwd.to_abs_path().ok().and_then(|cwd| built_in(command, cwd.as_path(), &output)) else {
        return;
    };
    warm(directory.clone());
    session.session_extension_data().get_or_init(Builds::default).lock().failed = Some(Failed { directory, attempts: 0 });
}

/// The folder whose workspace the command built.
fn built_in(command: &[String], cwd: &Path, output: &str) -> Option<PathBuf> {
    let has_manifest = |folder: &PathBuf| folder.ancestors().any(|folder| folder.join(MANIFEST).is_file());
    let text = command.join(" ");
    let given = text.split("--manifest-path").nth(1).and_then(|rest| {
        let rest = rest.trim_start_matches(['=', ' ']);
        let value = match rest.chars().next()? {
            quote @ ('"' | '\'') => rest[1..].split(quote).next()?,
            _ => rest.split_whitespace().next()?,
        };
        Some(folder(&cwd.join(value)))
    });
    // `Compiling name v0.1.0 (C:\path)` tells where the package is that failed.
    let failed = || {
        let name = output.split("could not compile `").nth(1)?.split('`').next()?;
        let line = output.lines().map(str::trim_start).find(|line| {
            let mut words = line.split_whitespace();
            matches!(words.next(), Some("Compiling" | "Checking")) && words.next() == Some(name)
        })?;
        Some(PathBuf::from(line.rsplit_once('(')?.1.trim_end().trim_end_matches(')')))
    };
    given.filter(has_manifest).or_else(|| Some(cwd.to_path_buf()).filter(has_manifest))
        .or_else(|| failed().filter(|folder| folder.is_absolute()).filter(has_manifest))
}

/// Everything that is still missing in the workspace of the last failed build. It is checked now, because edits can
/// have followed the build.
pub(crate) async fn take_notice(session: &Session) -> Option<ResponseItem> {
    let builds = session.session_extension_data().get::<Builds>()?;
    let failed = builds.lock().failed.take()?;
    let Some(missing) = missing(failed.directory.clone(), NOTICE_BUDGET).await else {
        let attempts = failed.attempts + 1;
        let mut state = builds.lock();
        if attempts < MAX_ATTEMPTS && state.failed.is_none() {
            state.failed = Some(Failed { attempts, ..failed });
        }
        return None;
    };
    let all = &missing.causes;
    let reported = Some(json!(all));
    let mut state = builds.lock();
    if all.is_empty() || state.reported == reported {
        return None;
    }
    let text = |count: usize| json!({
        "workspace": missing.workspace, "missing": &all[..count], "omitted": all.len() - count, "note": AFTER_BUILD,
    }).to_string();
    let count = (1..=all.len().min(MAX_BUILD_CAUSES)).rev()
        .find(|count| !AdditionalContextUserFragment::value_requires_recovery(&text(*count))).unwrap_or(1);
    state.reported = reported.filter(|_| count == all.len());
    Some(AdditionalContextUserFragment::runtime_notice(UNRESOLVED_NAMES, &text(count)))
}
