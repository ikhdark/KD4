use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::time::Duration;

use codex_protocol::protocol::ToolLifecycleTimerWait;
use codex_protocol::protocol::ToolLifecycleWakeReason;

use crate::scoped_workspace_gate::NativeAdditions;
use crate::scoped_workspace_gate::ScopedWorkspaceGate;
use crate::scoped_workspace_gate::WorkspaceLease;
use crate::tools::tool_dispatch_trace::observe_resource_wait;


#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum WorkspaceIdentity {
    LocalRepository(PathBuf),
    LocalOutsideRepository,
    Environment(String),
}

#[derive(Default)]
struct PatchGateRegistry {
    gates: HashMap<WorkspaceIdentity, Weak<ScopedWorkspaceGate>>,
    misses_until_cleanup: usize,
}

static PATCH_GATES: OnceLock<Mutex<PatchGateRegistry>> = OnceLock::new();

/// Time budget shared by discovery and ownership admission.
const PATCH_GATE_TIMEOUT: Duration = Duration::from_secs(10);

/// Holders a patch busy refusal names; its count still covers all of them.
const PATCH_GATE_HOLDER_LIMIT: usize = 4;

/// Do not persist near-instant discovery or ownership admission.
const GATE_WAIT_RECORD_THRESHOLD: Duration = Duration::from_millis(100);

/// Persists a contended admission wait with the active tool dispatch, so turn
/// profiles separate waiting behind another call, session or process from the
/// tool's own work. A wait dropped before it resolves was cancelled.
struct GateWaitRecord {
    wait_kind: &'static str,
    requested_timeout: Option<Duration>,
    started: tokio::time::Instant,
    wake_reason: ToolLifecycleWakeReason,
}

impl GateWaitRecord {
    fn begin(wait_kind: &'static str, requested_timeout: Option<Duration>) -> Self {
        Self {
            wait_kind,
            requested_timeout,
            started: tokio::time::Instant::now(),
            wake_reason: ToolLifecycleWakeReason::Cancelled,
        }
    }

    fn finish(mut self, wake_reason: ToolLifecycleWakeReason) {
        self.wake_reason = wake_reason;
    }
}

impl Drop for GateWaitRecord {
    fn drop(&mut self) {
        let waited = self.started.elapsed();
        if waited < GATE_WAIT_RECORD_THRESHOLD {
            return;
        }
        let Some(timing) = crate::tools::tool_dispatch_trace::active_tool_dispatch_timing() else {
            return;
        };
        let timeout_ms = self.requested_timeout.and_then(duration_ms);
        timing.record_timer_wait(ToolLifecycleTimerWait {
            wait_kind: self.wait_kind.to_string(),
            requested_timeout_ms: timeout_ms,
            effective_timeout_ms: timeout_ms,
            wake_reason: self.wake_reason,
            ..Default::default()
        });
    }
}

fn duration_ms(duration: Duration) -> Option<u64> {
    u64::try_from(duration.as_millis()).ok()
}

pub(crate) async fn acquire_patch_operation_with_timeout(
    environment: &codex_exec_server::Environment,
    cwd: &codex_utils_path_uri::PathUri,
) -> Result<WorkspaceLease, String> {
    acquire_patch_additions_with_timeout(environment, cwd, None).await
}

pub(crate) async fn acquire_patch_additions_with_timeout(
    environment: &codex_exec_server::Environment,
    cwd: &codex_utils_path_uri::PathUri,
    additions: Option<&[PathBuf]>,
) -> Result<WorkspaceLease, String> {
    let deadline = tokio::time::Instant::now() + PATCH_GATE_TIMEOUT;
    let discovery_record =
        GateWaitRecord::begin("patch_workspace_discovery", Some(PATCH_GATE_TIMEOUT));
    let discovered = tokio::time::timeout_at(deadline, async {
        if environment.is_remote() {
            return Ok::<_, String>((
                WorkspaceIdentity::Environment(environment.coordination_resource_id()),
                None,
            ));
        }
        let native_cwd = cwd.to_abs_path().map_err(patch_identity_error)?;
        let canonical_cwd = tokio::fs::canonicalize(native_cwd.as_path())
            .await
            .map_err(patch_identity_error)?;
        let repo = local_repository_root(&canonical_cwd).await?;
        let footprint = match additions {
            Some(paths) => NativeAdditions::resolve(
                repo.as_deref().unwrap_or(&canonical_cwd),
                native_cwd.as_path(),
                paths,
            )
            .await,
            None => None,
        };
        // Two cwd values in a non-Git tree need not have anything in common
        // below the filesystem root. Use one namespace, with proven disjoint
        // native footprints still able to proceed concurrently.
        let identity = repo.map_or(WorkspaceIdentity::LocalOutsideRepository, |root| {
            WorkspaceIdentity::LocalRepository(dunce::simplified(&root).to_path_buf())
        });
        Ok((identity, footprint))
    })
    .await;
    let (identity, footprint) = match discovered {
        Ok(discovered) if tokio::time::Instant::now() < deadline => {
            discovery_record.finish(ToolLifecycleWakeReason::Completed);
            discovered?
        }
        _ => {
            discovery_record.finish(ToolLifecycleWakeReason::Timeout);
            return Err(format!(
                "apply_patch: workspace discovery timed out after {} seconds before reaching the patch gate. No files were changed by this attempt; check that the workspace filesystem is responsive before retrying.",
                PATCH_GATE_TIMEOUT.as_secs()
            ));
        }
    };

    let record = GateWaitRecord::begin(
        "patch_gate",
        Some(deadline.saturating_duration_since(tokio::time::Instant::now())),
    );
    let gate = patch_gate(identity);
    let acquired = tokio::time::timeout_at(
        deadline,
        observe_resource_wait("resource:workspace_scoped", async {
            match footprint {
                Some(footprint) => footprint.acquire(Arc::clone(&gate)).await,
                None => Arc::clone(&gate).write_owned().await,
            }
        }),
    )
    .await;
    match acquired {
        Ok(lease) if tokio::time::Instant::now() < deadline => {
            record.finish(ToolLifecycleWakeReason::Completed);
            Ok(lease)
        }
        expired => {
            // An immediately ready grant can race the deadline. Release it
            // before looking for other holders.
            drop(expired);
            record.finish(ToolLifecycleWakeReason::Timeout);
            // The expired future already withdrew any claim. Do not repeat
            // workspace discovery to produce the timeout diagnostic.
            Err(patch_wait_timeout_message(&gate))
        }
    }
}

/// Names the attributed holders: a peer session's call cannot be resumed
/// from here, but its tool, age and access mode explain the refusal.
fn patch_wait_timeout_message(gate: &ScopedWorkspaceGate) -> String {
    let (count, holders) = gate.holders(PATCH_GATE_HOLDER_LIMIT);
    let mut message = format!(
        "apply_patch: workspace gate admission timed out ({} seconds including discovery). No files were changed by this attempt.",
        PATCH_GATE_TIMEOUT.as_secs(),
    );
    if holders.is_empty() {
        message.push_str(" No current holder is attributed to a tool call. A holder may have released the gate, or the patch footprint could not be revalidated before the deadline.");
    } else {
        for holder in &holders {
            let mode = if holder.shared { "shared" } else { "exclusive" };
            message.push_str(&format!(
                " Current gate holder: `{}` (call {}), {mode}, for {:.1} seconds.",
                holder.call.tool_name,
                holder.call.call_id,
                holder.admitted_at.elapsed().as_secs_f64(),
            ));
        }
        if count > holders.len() {
            message.push_str(&format!(" {} more holders omitted.", count - holders.len()));
        }
        message.push_str(
            " A holder call that is not one of yours belongs to another session or agent using the same gate.",
        );
        message.push_str(
            " Wait for a conflicting active operation to finish before retrying; do not restart it or bypass the workspace lock.",
        );
    }
    message
}

fn patch_identity_error(error: impl std::fmt::Display) -> String {
    format!("apply_patch: could not identify the local workspace: {error}. No files were changed by this attempt.")
}

/// Walk canonical ancestors, propagating probe errors other than absence.
/// Treating a failed marker lookup as a non-repository could open a second
/// lock namespace for a repository with active owners.
async fn local_repository_root(cwd: &Path) -> Result<Option<PathBuf>, String> {
    for root in cwd.ancestors() {
        match tokio::fs::symlink_metadata(root.join(".git")).await {
            Ok(_) => return Ok(Some(root.to_path_buf())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(patch_identity_error(error)),
        }
    }
    Ok(None)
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
