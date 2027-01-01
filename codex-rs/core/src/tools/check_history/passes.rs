//! Owns the record of the last pass of each check of a checkout, which all its sessions share.

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::SystemTime;

use codex_command_analysis::checks::CommandChecks;
use codex_git_utils::Tree;
use serde::Deserialize;
use serde::Serialize;

use super::Launch;
use super::Moment;
use super::Run;
use crate::session::session::Session;

const FILE: &str = "passes.json";
const MAX_PASSES: usize = 64;

/// A run that passed.
#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Pass {
    checks: CommandChecks,
    pub(super) tree: Tree,
    pub(super) position: i64,
    pub(super) at: SystemTime,
    /// The thread that ran it.
    pub(super) thread: String,
    /// Files written after it had started. Nobody knows which version it read.
    pub(super) unsettled: BTreeSet<String>,
}

impl Pass {
    pub(super) fn by(session: &Session, launch: &Launch, moment: Moment) -> Self {
        Self {
            checks: launch.checks.clone(), tree: moment.tree, position: moment.position, at: launch.at,
            thread: session.thread_id().to_string(), unsettled: moment.unsettled.into_iter().collect(),
        }
    }
}

/// One session writes at a time. Another process can still replace the file, which loses one pass.
static WRITING: Mutex<()> = Mutex::new(());

fn read(directory: &Path) -> Vec<Pass> {
    std::fs::read(directory.join(FILE)).ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn write(directory: &Path, passes: &[Pass]) -> std::io::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(&mut file, passes)?;
    file.persist(directory.join(FILE)).map_err(|error| error.error)?;
    Ok(())
}

pub(super) async fn remember(session: &Session, run: &Run) {
    let Some(moment) = run.moment().await else { return };
    let (snapshots, unsettled) = (moment.snapshots.clone(), run.unsettled(&moment).await);
    let pass = Pass { unsettled, ..Pass::by(session, &run.launch, moment) };
    let stored = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let _one = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
        let directory = snapshots.directory();
        let mut passes = read(directory);
        // The newest comes last. An earlier pass that this one answers for is of no more use.
        passes.retain(|earlier| earlier.at > pass.at || !pass.checks.covers(&earlier.checks));
        passes.push(pass);
        passes.sort_by_key(|pass| pass.at);
        let surplus = passes.len().saturating_sub(MAX_PASSES);
        write(directory, &passes[surplus..]).map_err(|error| error.to_string())
    }).await;
    if let Ok(Err(error)) = stored {
        tracing::warn!(%error, "the pass of a check was not recorded");
    }
}

/// The last pass before `failed` by any session of this checkout.
pub(super) async fn latest(failed: &Run) -> Option<Pass> {
    let directory: PathBuf = failed.moment().await?.snapshots.directory().to_path_buf();
    let passes = tokio::task::spawn_blocking(move || read(&directory)).await.ok()?;
    passes.into_iter().rev().find(|pass| pass.at < failed.launch.at && pass.checks.covers(&failed.launch.checks))
}
