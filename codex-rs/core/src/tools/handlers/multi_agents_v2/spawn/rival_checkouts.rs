//! Gives each racing writer a checkout of its own, and offers what it changed as a patch.

use codex_git_utils::WorkerCheckout;
use codex_git_utils::WorkerPatch;
use codex_git_utils::get_git_repo_root;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::handlers::argument_refusal;

use super::arguments::SpawnRequest;

const CHECKOUT_REFUSAL: &str = "spawn_agent_race";
const FOLDER: &str = ".local/scratch/race";

fn no_checkout(task_name: &str, error: &str) -> String {
    format!("Racing workers that edit files need a separate checkout each, and none could be made for {task_name}: {error}. Nothing was started.")
}

/// Fills in `cwd` where the caller left it out. The checkout has the files as they are now,
/// without what Git ignores.
pub(super) async fn provide(
    invocation: &ToolInvocation,
    request: &mut SpawnRequest,
) -> Result<Option<WorkerCheckout>, FunctionCallError> {
    let writes = request.assignment.write_scope.as_ref().is_some_and(|scopes| !scopes.is_empty());
    if !writes || request.cwd.is_some() {
        return Ok(None);
    }
    let refuse = |error: &str| argument_refusal(no_checkout(&request.task_name, error), CHECKOUT_REFUSAL);
    let Some(cwd) = invocation.step_context.environments.primary().map(|primary| primary.native_cwd().to_path_buf()) else {
        return Err(refuse("there is no local environment"));
    };
    // The call makes the folder unique: a task name can come back in a later race.
    let call = invocation.call_id.chars().filter(char::is_ascii_alphanumeric).collect::<String>();
    let name = format!("{}-{}", request.task_name, &call[call.len().saturating_sub(8)..]);
    let made = tokio::task::spawn_blocking(move || {
        let root = get_git_repo_root(&cwd).ok_or("the working directory is not in a Git repository")?;
        let root = dunce::simplified(&root).to_path_buf();
        WorkerCheckout::create(&root, &root.join(FOLDER).join(name))
    }).await.map_err(|error| refuse(&error.to_string()))?;
    let checkout = made.map_err(|error| refuse(&error))?;
    request.cwd = Some(checkout.folder().to_string_lossy().into_owned());
    Ok(Some(checkout))
}

/// For workers that never started.
pub(super) async fn discard(checkouts: Vec<Option<WorkerCheckout>>) {
    let removed = tokio::task::spawn_blocking(move || checkouts.iter().flatten().try_for_each(WorkerCheckout::remove)).await;
    if let Ok(Err(error)) = removed {
        tracing::warn!(error, "could not remove a checkout that no worker uses");
    }
}

/// What the root is told about the work in this checkout. Nothing is applied to its own files.
pub(super) async fn offer(path: &str, checkout: WorkerCheckout, won: bool) -> String {
    let folder = checkout.folder().display().to_string();
    let worker = path.to_string();
    tokio::task::spawn_blocking(move || {
        let file = checkout.folder().with_extension("patch");
        let text = match checkout.write_patch(&file) {
            Ok(WorkerPatch::Empty) => format!("{worker} changed no files."),
            Ok(WorkerPatch::Written { file, conflict: None }) => {
                format!("The changes of {worker} are in {} and apply cleanly with git apply.", file.display())
            }
            Ok(WorkerPatch::Written { file, conflict: Some(conflict) }) => {
                format!("The changes of {worker} are in {} and do not apply cleanly: {conflict}", file.display())
            }
            // The folder then stays as it is, so nothing is lost.
            Err(error) => return format!("The changes of {worker} stay in {folder}; no patch could be written: {error}"),
        };
        if won {
            // Its report names files in this folder.
            return format!("{text} Its checkout is {folder}.");
        }
        if let Err(error) = checkout.remove() {
            tracing::warn!(%error, folder, "could not remove the checkout of a worker that lost a race");
        }
        text
    }).await.unwrap_or_else(|error| error.to_string())
}
