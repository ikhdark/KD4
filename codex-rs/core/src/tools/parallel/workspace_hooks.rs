//! The lease, effects flag, task ownership and mutation receipt of a workspace hook.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::PathBuf;

use crate::FunctionCallError;
use crate::content_digests::content_digests;
use crate::tool_history::SourceDependencyV1;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::SharedTurnDiffTracker;
use std::sync::Arc;
use super::workspace_gate::acquire_non_cohort_workspace_gate;
use tokio_util::either::Either;
use tokio_util::sync::CancellationToken;
use tokio::sync::OwnedRwLockWriteGuard;
use crate::tools::parallel::input_fence::admit_code_mode_user_intent;

/// Arbitrary command hooks have unknown effects. Keep their lease and mutation
/// accounting alive even if their caller is cancelled; hook timeouts still apply.
// Poll entry and cancellation close the same admission state. Once entry
// wins, the retained hook owner may finish, but replay is not certified.
pub(super) const TOOL_HOOK_ENTERED: u8 = 1;
pub(super) const TOOL_HOOK_CLOSED: u8 = 2;

pub(in crate::tools) fn dispatch_hook_entered() -> bool {
    TOOL_HOOK_EFFECTS.try_with(|effects|
        effects.load(std::sync::atomic::Ordering::Acquire) & TOOL_HOOK_ENTERED != 0
    ).unwrap_or(false)
}

/// Most files and bytes that are compared around a hook. Beyond that every source counts as changed.
const MAX_COMPARED_FILES: usize = 512;
const MAX_COMPARED_BYTES: u64 = 32 * 1024 * 1024;

/// No file has this name. It stands for one that a hook may have added to a listed directory.
const POSSIBLE_NEW_FILE: &str = "*";

/// What the delivered reads and searches rest on, as it was before a hook ran.
struct SourcesBefore {
    contents: BTreeMap<PathBuf, Option<String>>,
    directories: Vec<PathBuf>,
}

impl SourcesBefore {
    /// None when they cannot all be compared.
    async fn capture(session: &Session, own: &BTreeSet<SourceDependencyV1>) -> Option<Self> {
        let mut sources = session.state.lock().await.current_source_dependencies();
        sources.extend(own.iter().cloned());
        let (mut files, mut directories) = (BTreeSet::new(), Vec::new());
        for source in sources {
            let path = source.locator()?;
            if source.recursive {
                directories.push(path.join(POSSIBLE_NEW_FILE));
            } else {
                files.insert(path);
            }
        }
        if files.len() > MAX_COMPARED_FILES {
            return None;
        }
        let mut bytes = 0;
        for file in &files {
            bytes += tokio::fs::metadata(file).await.map_or(0, |metadata| metadata.len());
        }
        if bytes > MAX_COMPARED_BYTES {
            return None;
        }
        let wanted = files.len();
        let contents = content_digests(files).await;
        // Nothing is known about a file that could not be read.
        (contents.len() == wanted).then_some(Self { contents, directories })
    }

    /// The paths whose outputs are no longer current.
    async fn changed(self) -> BTreeSet<PathBuf> {
        let now = content_digests(self.contents.keys().cloned()).await;
        self.contents
            .into_iter()
            .filter(|(path, content)| now.get(path) != Some(content))
            .map(|(path, _)| path)
            .chain(self.directories)
            .collect()
    }
}

pub(crate) async fn run_workspace_hook<T: Send + 'static>(
    session: Arc<Session>,
    turn: Arc<TurnContext>,
    tracker: SharedTurnDiffTracker,
    cancellation: CancellationToken,
    work: impl std::future::Future<Output = T> + Send + 'static,
) -> Result<T, FunctionCallError> {
    run_workspace_hook_with_receipt(session, turn, tracker, cancellation, BTreeSet::new(), work)
        .await
        .map(|(value, _)| value)
}

/// Identifies only the hook owner's own conservative mutation accounting.
/// It does not certify the command's effects or make earlier validation current.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WorkspaceHookMutationReceipt {
    before_revision: u64,
    after_revision: u64,
    /// Whether the call that the hook belongs to may have read something else than what is there now.
    pub(crate) own_sources_changed: bool,
}

impl WorkspaceHookMutationReceipt {
    /// Every source counts as changed.
    pub(crate) async fn record(session: &Session, tracker: &SharedTurnDiffTracker) -> Self {
        Self::record_changes(session, tracker, None, &BTreeSet::new()).await
    }

    async fn record_changes(
        session: &Session,
        tracker: &SharedTurnDiffTracker,
        changed: Option<BTreeSet<PathBuf>>,
        own: &BTreeSet<SourceDependencyV1>,
    ) -> Self {
        let own_sources_changed = own.is_empty()
            || changed.as_ref().is_none_or(|changed| own.iter().any(|source| source.is_affected_by(changed)));
        let receipt = {
            let mut tracker = crate::tools::tool_dispatch_trace::observe_resource_wait(
                "resource:diff_tracker",
                tracker.lock(),
            ).await;
            let before_revision = tracker.current_mutation_revision();
            tracker.record_hook_command();
            Self { before_revision, after_revision: tracker.current_mutation_revision(), own_sources_changed }
        };
        session.invalidate_tool_history_sources(changed, None).await;
        receipt
    }

    pub(crate) fn covers_only_hook_effect(&self, candidate: u64, current: u64) -> bool {
        self.before_revision == candidate
            && self.after_revision == current
            && self.before_revision.checked_add(1) == Some(self.after_revision)
    }
}

pub(crate) async fn run_workspace_hook_with_receipt<T: Send + 'static>(
    session: Arc<Session>,
    turn: Arc<TurnContext>,
    tracker: SharedTurnDiffTracker,
    cancellation: CancellationToken,
    // What the call that the hook belongs to has read.
    own_sources: BTreeSet<SourceDependencyV1>,
    work: impl std::future::Future<Output = T> + Send + 'static,
) -> Result<(T, Option<WorkspaceHookMutationReceipt>), FunctionCallError> {
    let inherited = HOOK_WORKSPACE_LEASE.try_with(Clone::clone).ok().flatten();
    let dispatch_hook_effects = TOOL_HOOK_EFFECTS.try_with(Clone::clone).ok();
    let user_intent = HOOK_USER_INTENT.try_with(Clone::clone).ok().flatten();
    let commit = session.retain_tool_dispatch_commit();
    let terminal_tasks = session.terminal_tasks.clone();
    // Tool hooks cross a task boundary. Carry only blocking attribution into
    // their retained owner; hook subprocesses are not tool process evidence.
    let blocking_timing = crate::tools::tool_dispatch_trace::active_tool_dispatch_timing();
    let run_hook = Box::pin(async move {
        let _commit = commit;
        let cancelled = || FunctionCallError::RespondToModel("hook cancelled before execution".into());
        let coordinator = &turn.workspace_execution_coordinator;
        let _lease = match inherited {
            Some(lease) => lease,
            None => {
                let acquire = acquire_non_cohort_workspace_gate(
                    Arc::clone(&coordinator.parallel_execution).write_owned(),
                    &turn.turn_timing_state,
                    &coordinator.global_gate_holders,
                );
                tokio::select! {
                    lease = acquire => Arc::new(lease),
                    _ = cancellation.cancelled() => return Err(cancelled()),
                }
            },
        };
        if cancellation.is_cancelled() {
            return Err(cancelled());
        }
        // The hook may have waited for a writer since its parent was checked.
        // Linearize its own effects against successful steering, without holding
        // the synchronous input fence across execution or storage work.
        admit_code_mode_user_intent(&session, user_intent.as_ref(), || ())?;
        let sources = SourcesBefore::capture(&session, &own_sources).await;
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut hook = Box::pin(futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
            codex_hooks::observe_command_effects(Arc::clone(&entered), work),
        )));
        // Like handler admission, hook entry is its first poll, not future construction.
        let first_poll = std::future::poll_fn(|cx| {
            if let Some(effects) = dispatch_hook_effects.as_ref() {
                use std::sync::atomic::Ordering;
                if effects.try_update(Ordering::AcqRel, Ordering::Acquire,
                    |state| (state & TOOL_HOOK_CLOSED == 0).then_some(state | TOOL_HOOK_ENTERED))
                    .is_err()
                {
                    return std::task::Poll::Ready(Err(cancelled()));
                }
            }
            std::task::Poll::Ready(Ok(std::future::Future::poll(hook.as_mut(), cx)))
        }).await?;
        let result = match first_poll {
            std::task::Poll::Ready(result) => result,
            std::task::Poll::Pending => hook.await,
        };
        let mutation_receipt = if entered.load(std::sync::atomic::Ordering::Acquire) {
            let changed = match sources {
                Some(sources) => Some(sources.changed().await),
                None => None,
            };
            Some(WorkspaceHookMutationReceipt::record_changes(&session, &tracker, changed, &own_sources).await)
        } else {
            None
        };
        match result {
            Ok(value) => Ok((value, mutation_receipt)),
            Err(_) => {
                tracing::warn!(target: "codex_core::tools::parallel", "workspace hook owner panicked");
                Err(FunctionCallError::Fatal("workspace hook owner panicked".into()))
            }
        }
    });
    let owned_hook = if let Some(timing) = blocking_timing {
        Either::Left(crate::tools::tool_dispatch_trace::scope_tool_blocking_timing(timing, run_hook))
    } else {
        Either::Right(run_hook)
    };
    terminal_tasks.spawn(owned_hook).await
        .map_err(|error| FunctionCallError::Fatal(format!("hook owner failed: {error}")))?
}

tokio::task_local! {
    pub(super) static HOOK_USER_INTENT: Option<(String, u64)>;
}

tokio::task_local! {
    pub(super) static HOOK_WORKSPACE_LEASE: Option<Arc<OwnedRwLockWriteGuard<()>>>;
    pub(super) static TOOL_HOOK_EFFECTS: Arc<std::sync::atomic::AtomicU8>;
}
