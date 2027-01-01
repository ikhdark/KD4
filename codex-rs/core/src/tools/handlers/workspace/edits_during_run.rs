//! Owns which published edits a finished build, check or test run does not cover, because
//! they changed a file it reads after it had started, and whether that could be established.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;

use codex_command_analysis::launch::launch_inputs;
use codex_shell_command::launch::LaunchContents;
use codex_verification::changes::eligible_build_input;
use serde_json::Value;
use serde_json::json;
use tokio::time::Instant;
use tokio::time::timeout_at;

use super::ledger::Edit;
use super::ledger::edits_after;
use super::ledger::key;
use super::ledger::position;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_context::TurnEnvironment;

const LIMIT: Duration = Duration::from_secs(3);
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Each model request makes one pass. A lock or a loaded disk usually clears between requests, and a
/// record that still fails on the third one is unlikely to recover. This also bounds the added delay.
const MAX_PASSES: u8 = 3;

/// A build, check or test command as it was launched.
pub(crate) struct Run {
    pub(crate) preview: String,
    pub(crate) contents: LaunchContents,
    pub(crate) cwd: PathBuf,
    pub(crate) environment: HashMap<String, String>,
}

/// A run, and the newest edit on record when it started. `None` if the record could not be read.
struct Started {
    run: Run,
    after: Option<i64>,
}

#[derive(Default)]
struct Running(Mutex<BTreeMap<String, Started>>);

struct Ended {
    call_id: String,
    owner: String,
    started: Started,
}

struct Waiting {
    run: Arc<Ended>,
    failed_passes: u8,
}

/// Kept for the session: a run can end after the turn that launched it.
#[derive(Default)]
struct Unreported(Mutex<Vec<Waiting>>);

/// What one pass settled about the finished runs. Each run is settled once.
#[derive(Default)]
pub(crate) struct Settled {
    /// One row for each run and file that the result does not cover.
    pub(crate) missed: Vec<Value>,
    /// One row for each run for which that stays unknown.
    pub(crate) not_compared: Vec<Value>,
}

pub(crate) async fn launched(turn: &TurnContext, call_id: &str, run: Run) {
    let after = position(turn.config.codex_home.as_path()).await;
    turn.extension_data.get_or_init(Running::default).0.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(call_id.to_owned(), Started { run, after });
}

/// Both the direct reply and the later End event report the same run. The first one counts.
pub(crate) fn ended(turn: &TurnContext, session: &Session, call_id: &str, environment: &TurnEnvironment) {
    let Some(running) = turn.extension_data.get::<Running>() else { return; };
    let started = running.0.lock().unwrap_or_else(PoisonError::into_inner).remove(call_id);
    if let Some(started) = started {
        let run = Arc::new(Ended { call_id: call_id.to_owned(), owner: environment.owner_id(), started });
        session.session_extension_data().get_or_init(Unreported::default).0.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Waiting { run, failed_passes: 0 });
    }
}

/// Compares the finished runs with the edits recorded since they started. A run leaves the list only
/// once it is settled, so a pass that fails or is cancelled loses none.
pub(crate) async fn settle_ended(
    session: &Session,
    turn: &TurnContext,
    environment: Option<&TurnEnvironment>,
) -> Settled {
    let mut settled = Settled::default();
    let Some(unreported) = session.session_extension_data().get::<Unreported>() else { return settled; };
    let Some(environment) = environment else { return settled; };
    let owner = environment.owner_id();
    let runs = unreported.0.lock().unwrap_or_else(PoisonError::into_inner)
        .iter().filter(|waiting| waiting.run.owner == owner)
        .map(|waiting| Arc::clone(&waiting.run)).collect::<Vec<_>>();
    if runs.is_empty() {
        return settled;
    }
    let writer = session.thread_id().to_string();
    let compared = compare(turn.config.codex_home.as_path(), &runs, writer.into()).await;
    let mut unreported = unreported.0.lock().unwrap_or_else(PoisonError::into_inner);
    for (run, missed) in runs.iter().zip(compared) {
        // An overlapping pass can have settled it.
        let Some(index) = unreported.iter().position(|waiting| Arc::ptr_eq(&waiting.run, run)) else { continue; };
        if let Some(missed) = missed {
            unreported.remove(index);
            settled.missed.extend(missed);
            continue;
        }
        let waiting = &mut unreported[index];
        waiting.failed_passes += 1;
        let failed_passes = waiting.failed_passes;
        tracing::warn!(call_id = %run.call_id, failed_passes, "a finished run could not be compared with later edits");
        // Without a position at its start, no later pass can tell either.
        if failed_passes >= MAX_PASSES || run.started.after.is_none() {
            unreported.remove(index);
            settled.not_compared.push(json!({"call_id": run.call_id, "command": run.started.run.preview}));
        }
    }
    settled
}

/// Whether a run is still kept for another pass because an earlier one failed.
pub(crate) fn has_failed_pass(session: &Session, environment: Option<&TurnEnvironment>) -> bool {
    let Some(unreported) = session.session_extension_data().get::<Unreported>() else { return false; };
    let Some(owner) = environment.map(TurnEnvironment::owner_id) else { return false; };
    let unreported = unreported.0.lock().unwrap_or_else(PoisonError::into_inner);
    unreported.iter().any(|waiting| waiting.failed_passes > 0 && waiting.run.owner == owner)
}

/// The rows of each run, in order. `None` for a run that could not be compared. Every run is compared
/// on its own, so that a slow one does not take the others with it.
async fn compare(home: &Path, runs: &[Arc<Ended>], writer: Arc<str>) -> Vec<Option<Vec<Value>>> {
    let deadline = Instant::now() + LIMIT;
    let edits = match runs.iter().filter_map(|run| run.started.after).min() {
        Some(after) => timeout_at(deadline, edits_after(home, after)).await.ok().flatten(),
        None => None,
    };
    let Some(edits) = edits.map(Arc::new) else { return vec![None; runs.len()]; };
    let comparisons = runs.iter().map(|run| {
        let (run, edits, writer) = (Arc::clone(run), Arc::clone(&edits), Arc::clone(&writer));
        timeout_at(deadline, tokio::task::spawn_blocking(move || missed_by(&run, &edits, &writer)))
    }).collect::<Vec<_>>();
    futures::future::join_all(comparisons).await.into_iter().map(|compared| compared.ok()?.ok()?).collect()
}

/// The rows of one run. `None` if it is not known where in the record it started.
fn missed_by(ended: &Ended, edits: &[Edit], writer: &str) -> Option<Vec<Value>> {
    let Started { run, after } = &ended.started;
    let after = (*after)?;
    // The first edit after the start tells what the run could still have read.
    let mut changed = BTreeMap::<&str, (&Edit, bool)>::new();
    for edit in edits.iter().filter(|edit| edit.seq > after) {
        let foreign = edit.owner != writer;
        changed.entry(&edit.key).and_modify(|(_, by_others)| *by_others |= foreign).or_insert((edit, foreign));
    }
    if changed.is_empty() {
        return Some(Vec::new());
    }
    let inputs = launch_inputs(&run.contents, &run.cwd, &run.environment);
    let keys = |paths: &[PathBuf]| paths.iter().map(|path| key(path)).collect::<BTreeSet<_>>();
    let (files, packages, directories) = (keys(&inputs.files), keys(&inputs.packages), keys(&inputs.directories));
    Some(changed.into_values().filter_map(|(edit, by_others)| {
        let read = files.contains(&edit.key)
            || package(&edit.path).is_some_and(|package| {
                packages.contains(&key(package)) && read_by_cargo(package, &edit.path)
            })
            || directories.iter().any(|directory| {
                Path::new(&edit.key).strip_prefix(directory).is_ok_and(eligible_build_input)
            });
        if !read {
            return None;
        }
        let current = current(&edit.path);
        if current == Current::Digest(edit.before.clone().unwrap_or_default())
            || current == Current::Missing && edit.before.is_none()
        {
            return None;
        }
        let mut row = json!({
            "call_id": ended.call_id, "command": run.preview, "path": edit.path,
            "previous_sha256": edit.before,
        });
        match current {
            Current::Digest(digest) => row["observed_sha256"] = digest.into(),
            Current::Missing => row["deleted"] = true.into(),
            Current::Unknown => {}
        }
        if by_others {
            row["by_another_session"] = true.into();
        }
        Some(row)
    }).collect())
}

/// The folder of the Cargo package that a file belongs to.
fn package(path: &Path) -> Option<&Path> {
    path.ancestors().skip(1).find(|directory| directory.join("Cargo.toml").is_file())
}

/// Below its folder a package can embed any kind of file, for example a prompt. One that lies
/// directly in the folder and is neither source nor configuration only describes the package,
/// and a hidden folder holds what belongs to a tool.
fn read_by_cargo(package: &Path, path: &Path) -> bool {
    path.strip_prefix(package).is_ok_and(|relative| {
        let folders = relative.parent().unwrap_or(relative).components();
        let hidden = folders.clone().any(|folder| folder.as_os_str().to_string_lossy().starts_with('.'));
        !hidden && (folders.count() > 0 || eligible_build_input(relative))
    })
}

#[derive(PartialEq)]
pub(super) enum Current {
    Digest(String),
    Missing,
    Unknown,
}

pub(super) fn current(path: &Path) -> Current {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.len() <= MAX_FILE_BYTES => std::fs::read(path)
            .map_or(Current::Unknown, |bytes| Current::Digest(crate::tool_history::sha256(&bytes))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Current::Missing,
        _ => Current::Unknown,
    }
}
