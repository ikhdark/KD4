//! Starts writers of the same file one after the other, in the order in which they were asked for.

use std::path::PathBuf;
use std::sync::Arc;

use codex_agent_task_store::RepoScope;
use codex_agent_task_store::normalize_declared_scopes;
use codex_agent_task_store::repository_workspace_id;
use codex_git_utils::get_git_repo_root;

use crate::session::session::Session;
use crate::tools::context::ToolInvocation;

use super::arguments::SpawnRequest;
use super::unstarted::UnstartedSpawns;

/// What a spawn may write, and in which checkout.
#[derive(Debug)]
pub(super) struct Footprint {
    pub(super) workspace_id: String,
    pub(super) scopes: Vec<RepoScope>,
    /// The scopes that name a folder. Two workers can share one without touching the same file.
    folders: Vec<String>,
}

impl Footprint {
    /// None without a write scope, or when it cannot be read. Admission reports the latter.
    pub(super) async fn of(invocation: &ToolInvocation, request: &SpawnRequest) -> Option<Self> {
        let declared = request.assignment.write_scope.clone().filter(|scopes| !scopes.is_empty())?;
        let cwd = match &request.cwd {
            Some(cwd) => PathBuf::from(cwd),
            None => invocation.step_context.environments.primary()?.native_cwd().to_path_buf(),
        };
        tokio::task::spawn_blocking(move || {
            let root = get_git_repo_root(&cwd).unwrap_or(cwd);
            let scopes = normalize_declared_scopes(&root, &declared).ok()?;
            let folders = scopes.iter().filter(|scope| root.join(&scope.path).is_dir())
                .map(|scope| scope.path.clone()).collect();
            Some(Self { workspace_id: repository_workspace_id(&root).ok()?, scopes, folders })
        }).await.ok().flatten()
    }

    /// Both name this very file. A shared folder says nothing about the files in it.
    fn names_file_of(&self, scopes: &[RepoScope]) -> bool {
        self.scopes.iter().any(|own| !self.folders.contains(&own.path)
            && scopes.iter().any(|other| other.covers_path(&own.path) && own.covers_path(&other.path)))
    }

    fn covers_any(&self, paths: &[String]) -> bool {
        paths.iter().any(|path| self.scopes.iter().any(|scope| scope.covers_path(path)))
    }
}

/// The workers that are to finish first: each one has this file in its contract, or has already
/// changed a file that the new worker may write.
pub(super) async fn earlier_writers(session: &Session, own: &Arc<Footprint>) -> Vec<String> {
    let coordinator = session.services.agent_control.task_coordinator();
    let mut writers = UnstartedSpawns::of(session).writers(|other| {
        other.workspace_id == own.workspace_id && own.names_file_of(&other.scopes)
    });
    for binding in coordinator.bindings_for_recovery() {
        let Ok(task) = coordinator.get_agent_task_authorization(binding.assignment_id).await else { continue };
        if task.current_attempt.state.is_terminal() || task.assignment.workspace_id != own.workspace_id
            || !task.assignment.write_scope.iter().any(|scope| own.scopes.iter().any(|mine| mine.overlaps(scope)))
        {
            continue;
        }
        let patched = match coordinator.store() {
            _ if own.names_file_of(&task.assignment.write_scope) => true,
            Some(store) => store.attempt_patch_paths(&task.assignment, task.current_attempt.attempt_id).await
                .is_ok_and(|(paths, _)| own.covers_any(&paths)),
            None => false,
        };
        if patched {
            writers.push(binding.agent_path);
        }
    }
    writers
}
