//! Owns which published edits a finished build, check or test run does not cover, because
//! they changed a file it reads after it had started.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;

use codex_command_analysis::launch::launch_inputs;
use codex_shell_command::launch::LaunchContents;
use codex_verification::changes::eligible_build_input;
use serde_json::Value;
use serde_json::json;

use super::ledger::Edit;
use super::ledger::edits_after;
use super::ledger::key;
use super::ledger::position;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_context::TurnEnvironment;

const LIMIT: Duration = Duration::from_secs(3);
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// A build, check or test command as it was launched.
pub(crate) struct Run {
    pub(crate) preview: String,
    pub(crate) contents: LaunchContents,
    pub(crate) cwd: PathBuf,
    pub(crate) environment: HashMap<String, String>,
}

/// A run, and the newest edit on record when it started.
struct Started {
    run: Run,
    after: i64,
}

#[derive(Default)]
struct Running(Mutex<BTreeMap<String, Started>>);

struct Ended {
    call_id: String,
    owner: String,
    started: Started,
}

/// Kept for the session: a run can end after the turn that launched it.
#[derive(Default)]
struct Unreported(Mutex<Vec<Ended>>);

pub(crate) async fn launched(turn: &TurnContext, call_id: &str, run: Run) {
    if let Some(after) = position(turn.config.codex_home.as_path()).await {
        turn.extension_data.get_or_init(Running::default).0.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(call_id.to_owned(), Started { run, after });
    }
}

/// Both the direct reply and the later End event report the same run. The first one counts.
pub(crate) fn ended(turn: &TurnContext, session: &Session, call_id: &str, environment: &TurnEnvironment) {
    let Some(running) = turn.extension_data.get::<Running>() else { return; };
    let started = running.0.lock().unwrap_or_else(PoisonError::into_inner).remove(call_id);
    if let Some(started) = started {
        session.session_extension_data().get_or_init(Unreported::default).0.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Ended { call_id: call_id.to_owned(), owner: environment.owner_id(), started });
    }
}

/// One row for each run and file, reported once.
pub(crate) async fn missed_edits(
    session: &Session,
    turn: &TurnContext,
    environment: Option<&TurnEnvironment>,
) -> Vec<Value> {
    let Some(unreported) = session.session_extension_data().get::<Unreported>() else { return Vec::new(); };
    let Some(environment) = environment else { return Vec::new(); };
    let owner = environment.owner_id();
    let runs = unreported.0.lock().unwrap_or_else(PoisonError::into_inner)
        .extract_if(.., |run| run.owner == owner).collect::<Vec<_>>();
    let Some(after) = runs.iter().map(|run| run.started.after).min() else { return Vec::new(); };
    let writer = session.thread_id().to_string();
    let compare = async {
        let edits = edits_after(turn.config.codex_home.as_path(), after).await;
        if edits.is_empty() {
            return Vec::new();
        }
        tokio::task::spawn_blocking(move || {
            runs.iter().flat_map(|run| missed_by(run, &edits, &writer)).collect()
        }).await.unwrap_or_default()
    };
    tokio::time::timeout(LIMIT, compare).await.unwrap_or_else(|_| {
        tracing::warn!("comparing finished runs with later edits exceeded its time limit");
        Vec::new()
    })
}

fn missed_by(ended: &Ended, edits: &[Edit], writer: &str) -> Vec<Value> {
    let Started { run, after } = &ended.started;
    // The first edit after the start tells what the run could still have read.
    let mut changed = BTreeMap::<&str, (&Edit, bool)>::new();
    for edit in edits.iter().filter(|edit| edit.seq > *after) {
        let foreign = edit.owner != writer;
        changed.entry(&edit.key).and_modify(|(_, by_others)| *by_others |= foreign).or_insert((edit, foreign));
    }
    if changed.is_empty() {
        return Vec::new();
    }
    let inputs = launch_inputs(&run.contents, &run.cwd, &run.environment);
    let keys = |paths: &[PathBuf]| paths.iter().map(|path| key(path)).collect::<BTreeSet<_>>();
    let (files, packages, directories) = (keys(&inputs.files), keys(&inputs.packages), keys(&inputs.directories));
    changed.into_values().filter_map(|(edit, by_others)| {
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
    }).collect()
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
enum Current {
    Digest(String),
    Missing,
    Unknown,
}

fn current(path: &Path) -> Current {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.len() <= MAX_FILE_BYTES => std::fs::read(path)
            .map_or(Current::Unknown, |bytes| Current::Digest(crate::tool_history::sha256(&bytes))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Current::Missing,
        _ => Current::Unknown,
    }
}
