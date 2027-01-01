//! Discover the patch workspace and let patch and handoff operations wait for their turn in it.
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_protocol::protocol::ToolLifecycleWakeReason;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_utils_absolute_path::AbsolutePathBuf;

use crate::git_workspace::nearest_git_marker;
use crate::scoped_workspace_gate::NativeFootprint;
use crate::scoped_workspace_gate::OperationWait;
use crate::scoped_workspace_gate::ScopedWorkspaceGate;
use crate::scoped_workspace_gate::WorkspaceGateCall;
use crate::scoped_workspace_gate::WorkspaceLease;

const RESOLVE_ADMISSION: &str =
    "Resolve the reported admission issue through the owning checkout and native guarded workflow before submitting this again.";
const RETRY_WHEN_FREE: &str =
    "Submit the same call again once the operation named in the message has finished; nothing of it was started. Until then continue with work that does not edit this repository. Do not split, shorten or reroute the call to get around the wait.";

const RETRY_WHEN_ANSWERED: &str =
    "Submit the same call again once the filesystem of the workspace answers, for example when its folder can be listed. Nothing of the call was started, and no other operation has to finish first.";

/// Why an operation was not admitted. It started nothing in either case. The caller names itself.
#[derive(Debug)]
pub(crate) enum AdmissionRefusal {
    /// The workspace is not known, and waiting does not change that.
    Unidentified(String),
    /// Others held the workspace for the whole time.
    Busy(String),
    /// Its filesystem did not answer for the whole time, so nobody is known to hold it.
    Unanswered(String),
}

impl AdmissionRefusal {
    pub(crate) fn into_failure(self, message: impl FnOnce(&str) -> String) -> ToolFailure {
        let (mut failure, action) = match self {
            Self::Unidentified(reason) => (
                ToolFailure::handler_refusal(ToolFailureCode::Failed, message(&reason), "workspace_admission"),
                RESOLVE_ADMISSION,
            ),
            Self::Busy(reason) => {
                (ToolFailure::no_effects(ToolFailureCode::RetryableFailure, message(&reason)), RETRY_WHEN_FREE)
            }
            Self::Unanswered(reason) => {
                (ToolFailure::no_effects(ToolFailureCode::RetryableFailure, message(&reason)), RETRY_WHEN_ANSWERED)
            }
        };
        failure.safe_next_actions = vec![action.into()];
        failure
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum WorkspaceIdentity {
    LocalRepository(PathBuf),
    LocalOutsideRepository,
}

#[derive(Default)]
struct PatchGateRegistry {
    gates: HashMap<WorkspaceIdentity, Weak<ScopedWorkspaceGate>>,
    misses_until_cleanup: usize,
}

static PATCH_GATES: OnceLock<Mutex<PatchGateRegistry>> = OnceLock::new();

/// A responsive filesystem names the workspace well within this.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest wait for a turn. The guards of the operation are checked after it, so nothing stale is
/// written, and cancelling the call withdraws the wait.
const TURN_TIMEOUT: Duration = Duration::from_millis(codex_code_mode::WORKSPACE_WRITE_WAIT_MS);
/// A patch that hangs on a dead drive must not hold up the others for good.
const LONGEST_QUEUE: Duration = Duration::from_secs(60 * 60);
/// What a nested call keeps of its own deadline for the work after the wait.
const WORK_RESERVE: Duration = Duration::from_secs(45);

fn turn_deadline(nested_deadline: Option<std::time::Instant>) -> tokio::time::Instant {
    let now = tokio::time::Instant::now();
    let limit = now + TURN_TIMEOUT;
    nested_deadline.map_or(limit, |outer| {
        tokio::time::Instant::from_std(outer).checked_sub(WORK_RESERVE).unwrap_or(now)
            .max(now + DISCOVERY_TIMEOUT)
            .min(limit)
    })
}

/// What must hold still while an operation runs. Operations whose claims are disjoint run together.
pub(crate) enum OperationClaim<'a> {
    /// The files that a patch adds or updates, relative to the operation's folder.
    Endpoints(&'a [PathBuf]),
    /// Files or folders below `root`, with everything in them.
    Subtrees { root: &'a Path, paths: &'a [PathBuf] },
    /// Everything, where the affected paths cannot be named in advance.
    Workspace,
}

pub(crate) async fn acquire_patch_operation_with_timeout(
    native_cwd: &AbsolutePathBuf,
    claim: OperationClaim<'_>,
    call: WorkspaceGateCall,
    nested_deadline: Option<std::time::Instant>,
) -> Result<WorkspaceLease, AdmissionRefusal> {
    let deadline = tokio::time::Instant::now() + DISCOVERY_TIMEOUT;
    let mut record = OperationWait::begin(call.clone(), DISCOVERY_TIMEOUT);
    let discovered = tokio::time::timeout_at(deadline, async {
        let canonical_cwd = tokio::fs::canonicalize(native_cwd.as_path())
            .await
            .map_err(patch_identity_error)?;
        let repo = local_repository_root(canonical_cwd.clone()).await?;
        let root = repo.as_deref().unwrap_or(&canonical_cwd);
        let footprint = match claim {
            OperationClaim::Endpoints(paths) =>
                NativeFootprint::resolve(root, native_cwd.as_path(), paths).await,
            OperationClaim::Subtrees { root: owner, paths } => {
                // A folder outside this gate's repository is not claimed by name: everything is.
                let paths = paths.iter().map(|path| owner.join(path)).collect::<Vec<_>>();
                NativeFootprint::resolve_subtrees(root, &paths).await
            }
            OperationClaim::Workspace => None,
        };
        // Two cwd values in a non-Git tree need not have anything in common
        // below the filesystem root. Use one namespace, with proven disjoint
        // native footprints still able to proceed concurrently.
        let identity = repo.map_or(WorkspaceIdentity::LocalOutsideRepository, |root| {
            WorkspaceIdentity::LocalRepository(dunce::simplified(&root).to_path_buf())
        });
        Ok::<_, AdmissionRefusal>((identity, footprint))
    })
    .await;
    let (identity, footprint) = match discovered {
        Ok(discovered) if tokio::time::Instant::now() < deadline => {
            match discovered {
                Ok(value) => value,
                Err(error) => {
                    record.finish(ToolLifecycleWakeReason::Completed);
                    return Err(error);
                }
            }
        }
        _ => {
            record.finish(ToolLifecycleWakeReason::Timeout);
            return Err(AdmissionRefusal::Unanswered(format!(
                "workspace discovery timed out after {} seconds before reaching the patch gate; check that the workspace filesystem is responsive before retrying.",
                DISCOVERY_TIMEOUT.as_secs()
            )));
        }
    };

    let waiting = tokio::time::Instant::now();
    let deadline = turn_deadline(nested_deadline);
    record.admission(footprint.is_some(), deadline);
    let gate = patch_gate(identity);
    let behind_patches = record.behind_patches();
    let mut deadline = deadline;
    let acquired = {
        let mut admission = std::pin::pin!(crate::scoped_workspace_gate::WORKSPACE_GATE_CALL.scope(call, async {
            match footprint {
                Some(footprint) => footprint.acquire_tracked(gate, Some(&mut record)).await,
                None => gate.write_tracked(&mut record).await,
            }
        }));
        loop {
            let acquired = tokio::time::timeout_at(deadline, admission.as_mut()).await;
            // Patches ahead end by themselves, so keep the place instead of asking for the call
            // again. A nested call has a deadline of its own.
            if acquired.is_ok() || nested_deadline.is_some() || !behind_patches.load(Ordering::Relaxed)
                || waiting.elapsed() >= LONGEST_QUEUE
            {
                break acquired;
            }
            deadline += TURN_TIMEOUT;
        }
    };
    match acquired {
        Ok(lease) if tokio::time::Instant::now() < deadline => {
            record.finish(ToolLifecycleWakeReason::Completed);
            Ok(lease)
        }
        expired => {
            // A racing late grant still releases before we render diagnostics.
            drop(expired);
            let detail = record.timeout_detail();
            record.finish(ToolLifecycleWakeReason::Timeout);
            Err(AdmissionRefusal::Busy(format!(
                "workspace gate admission timed out after {} seconds.{detail}",
                waiting.elapsed().as_secs(),
            )))
        }
    }
}

fn patch_identity_error(error: impl std::fmt::Display) -> AdmissionRefusal {
    AdmissionRefusal::Unidentified(format!("could not identify the local workspace: {error}."))
}

/// Treating a failed marker lookup as a non-repository could open a second
/// lock namespace for a repository with active owners.
async fn local_repository_root(cwd: PathBuf) -> Result<Option<PathBuf>, AdmissionRefusal> {
    tokio::task::spawn_blocking(move || {
        let marker = nearest_git_marker(&cwd, |_| {})?;
        Ok(marker.map(|(root, _)| root.to_path_buf()))
    })
    .await
    .unwrap_or_else(|_| Err(std::io::Error::other("background task failed")))
    .map_err(patch_identity_error)
}

fn patch_gate(identity: WorkspaceIdentity) -> Arc<ScopedWorkspaceGate> {
    let mut registry = PATCH_GATES
        .get_or_init(|| Mutex::new(PatchGateRegistry::default()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(gate) = registry.gates.get(&identity).and_then(Weak::upgrade) {
        return gate;
    }

    // Budget cleanup by the size observed at the last sweep. With N live
    // identities, wait for roughly N misses before scanning them again.
    if registry.misses_until_cleanup == 0 {
        registry.gates.retain(|_, gate| gate.strong_count() > 0);
        let live = registry.gates.len().max(64);
        if registry.gates.capacity() > live.saturating_mul(4) {
            registry.gates.shrink_to_fit();
        }
        registry.misses_until_cleanup = live;
    }
    registry.misses_until_cleanup -= 1;

    let gate = Arc::new(ScopedWorkspaceGate::default());
    registry.gates.insert(identity, Arc::downgrade(&gate));
    gate
}
