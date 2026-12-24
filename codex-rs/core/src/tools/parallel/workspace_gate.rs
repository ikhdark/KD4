use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::time::Duration;
use tokio::sync::OwnedRwLockReadGuard;
use tokio::sync::OwnedRwLockWriteGuard;
use tokio::sync::RwLock;
use tokio::time::Instant as TokioInstant;
use tracing::warn;
use crate::scoped_workspace_gate::WORKSPACE_GATE_CALL;
use crate::scoped_workspace_gate::WorkspaceGateCall;
use crate::scoped_workspace_gate::WorkspaceGateHolder;
use crate::tools::context::ToolPayload;
use crate::tools::registry::AnyToolResult;
use crate::tools::router::ToolCall;
use crate::tools::router::ToolCallSource;
use crate::turn_timing::TurnTimingState;
use futures::FutureExt;

use super::timing::LifecycleCounter;
use super::timing::LifecycleCounterGuard;

fn workspace_tool_may_use_parallel_gate(supports_parallel: bool, workspace_capable: bool) -> bool {
    supports_parallel && !workspace_capable
}

fn canonical_workspace_resource_key(
    classification: Option<&crate::tool_history::WorkspaceCallClassification>,
    cache: &crate::git_workspace::WorkspaceRootCache,
) -> Option<std::path::PathBuf> {
    let classification = classification?;
    cache.resolve(&classification.workspace_cwd).ok().flatten()
}

pub(super) async fn workspace_resource_key_for_admission(
    classification: &crate::tool_history::WorkspaceCallClassification,
    cache: &Arc<crate::git_workspace::WorkspaceRootCache>,
    supports_parallel: bool,
    workspace_capable: bool,
    allow_native_filesystem_reads: bool,
) -> Option<std::path::PathBuf> {
    if !supports_parallel || !workspace_capable || !allow_native_filesystem_reads {
        return None;
    }
    // Root validation touches .git markers, so cache hits also run off-runtime.
    let classification = classification.clone();
    let cache = Arc::clone(cache);
    tokio::task::spawn_blocking(move || {
        canonical_workspace_resource_key(Some(&classification), cache.as_ref())
    })
    .await
    .unwrap_or_else(|error| {
        // Failed discovery retains conservative global workspace serialization.
        warn!(target: "codex_core::tools::parallel", %error, "workspace resource discovery worker failed");
        None
    })
}

#[derive(Debug)]
pub(super) struct WorkspaceAdmissionPlan {
    pub(super) native_additions: Option<crate::scoped_workspace_gate::NativeAdditions>,
    pub(super) native_read_cohort: bool,
    pub(super) resource_key: Option<std::path::PathBuf>,
    pub(super) shared_resource: bool,
    pub(super) supports_parallel: bool,
    pub(super) workspace_capable: bool,
}

impl WorkspaceAdmissionPlan {
    /// A dispatch hold can invalidate a queued footprint. Retrying admission
    /// must not reuse its resource, join a read cohort or rerun any hooks.
    pub(super) fn exclusive() -> Self {
        Self {
            native_additions: None,
            native_read_cohort: false,
            resource_key: None,
            shared_resource: false,
            supports_parallel: false,
            workspace_capable: true,
        }
    }
}

pub(super) fn workspace_admission_plan(
    permits_shared_observation: bool,
    classification: &crate::tool_history::WorkspaceCallClassification,
    resource_key: Option<std::path::PathBuf>,
    supports_parallel: bool,
    workspace_capable: bool,
) -> WorkspaceAdmissionPlan {
    WorkspaceAdmissionPlan {
        native_additions: None,
        native_read_cohort: false,
        resource_key,
        shared_resource: classification.observes_workspace && permits_shared_observation,
        supports_parallel,
        workspace_capable,
    }
}

fn workspace_resource_gate(
    workspace_execution: &Mutex<
        std::collections::HashMap<
            std::path::PathBuf,
            Weak<crate::scoped_workspace_gate::ScopedWorkspaceGate>,
        >,
    >,
    resource_key: std::path::PathBuf,
) -> Arc<crate::scoped_workspace_gate::ScopedWorkspaceGate> {
    let mut gates = workspace_execution
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(gate) = gates.get(&resource_key).and_then(Weak::upgrade) {
        return gate;
    }
    gates.retain(|_, gate| gate.strong_count() > 0);
    let gate = Arc::new(crate::scoped_workspace_gate::ScopedWorkspaceGate::default());
    gates.insert(resource_key, Arc::downgrade(&gate));
    gate
}

pub(super) enum WorkspaceResourceGateGuard {
    Shared {
        _guard: crate::scoped_workspace_gate::WorkspaceLease,
    },
    Exclusive {
        _guard: crate::scoped_workspace_gate::WorkspaceLease,
    },
    Scoped {
        _guard: crate::scoped_workspace_gate::WorkspaceLease,
    },
}

pub(super) enum WorkspaceGateGuard {
    NestedDeadline {
        _guard: Arc<WorkspaceGateGuard>,
    },
    ReadCohort {
        _guard: Arc<WorkspaceReadCohort>,
    },
    HookExclusive {
        _guard: Arc<OwnedRwLockWriteGuard<()>>,
    },
    Attributed {
        guard: Box<WorkspaceGateGuard>,
        holder: WorkspaceGlobalHolder,
    },
    Shared {
        _guard: OwnedRwLockReadGuard<()>,
    },
    Exclusive {
        _guard: OwnedRwLockWriteGuard<()>,
    },
    ResourceScoped {
        _resource: WorkspaceResourceGateGuard,
        _global: OwnedRwLockReadGuard<()>,
    },
}

impl WorkspaceGateGuard {
    pub(super) fn is_globally_exclusive(&self) -> bool {
        match self {
            Self::HookExclusive { .. } | Self::Exclusive { .. } => true,
            Self::Attributed { guard, .. } => guard.is_globally_exclusive(),
            _ => false,
        }
    }

    /// An owner-declared native footprint is still a writer's claim. It is kept
    /// wherever the opaque exclusive lease it narrows would have been kept.
    pub(super) fn holds_native_footprint(&self) -> bool {
        match self {
            Self::ResourceScoped {
                _resource: WorkspaceResourceGateGuard::Scoped { .. },
                ..
            } => true,
            Self::Attributed { guard, .. } => guard.holds_native_footprint(),
            _ => false,
        }
    }

    pub(super) fn attributed(self, holders: &WorkspaceGlobalHolders, shared: bool) -> Self {
        let Ok(holder) = WORKSPACE_GATE_CALL.try_with(|call| Arc::new(call.admitted(shared)))
        else {
            return self;
        };
        holders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .holders
            .push(Arc::clone(&holder));
        Self::Attributed {
            guard: Box::new(self),
            holder: WorkspaceGlobalHolder {
                holders: Arc::clone(holders),
                holder,
            },
        }
    }

    pub(super) fn downgrade_for_observation(self) -> Self {
        match self {
            Self::Attributed { guard, holder } => Self::Attributed {
                guard: Box::new(guard.downgrade_for_observation()),
                holder,
            },
            Self::ResourceScoped {
                _resource: WorkspaceResourceGateGuard::Exclusive { _guard },
                _global,
            } => Self::ResourceScoped {
                _resource: WorkspaceResourceGateGuard::Shared {
                    _guard: _guard.downgrade(),
                },
                _global,
            },
            // Resource-scoped writers hold a shared global guard. Downgrading
            // an unknown-resource exclusive guard would admit those writers,
            // so retain that barrier until the workspace identity is captured.
            other => other,
        }
    }
}

pub(super) type WorkspaceGlobalHolders = Arc<Mutex<WorkspaceGlobalState>>;

#[derive(Debug, Default)]
pub(super) struct WorkspaceGlobalState {
    holders: Vec<Arc<WorkspaceGateHolder>>,
    read_cohort: Weak<WorkspaceReadCohort>,
    cohort_closed: bool,
    cohort_arrivals: usize,
}

pub(super) struct WorkspaceReadCohort {
    admission: futures::future::Shared<
        futures::future::BoxFuture<'static, Arc<OwnedRwLockWriteGuard<()>>>,
    >,
}

fn close_read_cohort(holders: &WorkspaceGlobalHolders) {
    let mut state = holders
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state.cohort_closed = true;
}

async fn acquire_read_cohort(
    gate: Arc<RwLock<()>>,
    timing: &Arc<TurnTimingState>,
    holders: &WorkspaceGlobalHolders,
) -> Arc<WorkspaceReadCohort> {
    let mut active_admission = None;
    let mut selected_cohort = None;
    observe_global_workspace_wait(timing, std::future::poll_fn(|cx| {
        if let Some(admission) = active_admission.as_mut() {
            return std::future::Future::poll(std::pin::Pin::new(admission), cx);
        }
        let mut state = holders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A finite cohort cannot be extended indefinitely by a read stream.
        let cohort = if !state.cohort_closed
            && state.cohort_arrivals < 16
            && let Some(cohort) = state.read_cohort.upgrade()
        {
            state.cohort_arrivals += 1;
            drop(state);
            cohort
        } else {
            // Readers queued behind a writer (or a full cohort) share the
            // next lease. Use an exclusive barrier because known-root writers
            // take a shared global lease after their scoped lease.
            let gate = Arc::clone(&gate);
            let cohort = Arc::new(WorkspaceReadCohort {
                admission: async move { Arc::new(gate.write_owned().await) }
                    .boxed()
                    .shared(),
            });
            // Register the acquisition under the admission mutex before any
            // writer can close the cohort. Keep this caller's real waker, and
            // let the resulting Pending reach the wait observer after unlock.
            let admission = active_admission.insert(cohort.admission.clone());
            let outcome = std::future::Future::poll(std::pin::Pin::new(admission), cx);
            state.read_cohort = Arc::downgrade(&cohort);
            state.cohort_closed = false;
            state.cohort_arrivals = 1;
            selected_cohort = Some(cohort);
            return outcome;
        };
        let admission = active_admission.insert(cohort.admission.clone());
        selected_cohort = Some(cohort);
        std::future::Future::poll(std::pin::Pin::new(admission), cx)
    })).await;
    selected_cohort.unwrap_or_else(|| unreachable!("completed admission must have a selected cohort"))
}

pub(super) struct WorkspaceGlobalHolder {
    holders: WorkspaceGlobalHolders,
    holder: Arc<WorkspaceGateHolder>,
}

impl Drop for WorkspaceGlobalHolder {
    fn drop(&mut self) {
        self.holders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .holders
            .retain(|holder| !Arc::ptr_eq(holder, &self.holder));
    }
}

pub(in crate::tools) const WORKSPACE_GATE_TIMEOUT_KIND: &str = "workspace_gate_timeout";

#[derive(Debug)]
pub(super) struct WorkspaceGateTimeout {
    message: String,
    wait_ms: u64,
    holder_count: usize,
    holder_call_ids: Vec<String>,
}

impl WorkspaceGateTimeout {
    pub(super) fn into_tool_result(self, call_id: String, payload: ToolPayload) -> AnyToolResult {
        AnyToolResult::new(
            call_id,
            payload,
            // Return failure as data, never a rejected JS
            // promise that could cancel sibling calls.
            crate::tools::context::boxed_tool_output(
                codex_tools::JsonToolOutput::with_success(
                    serde_json::json!({
                        "kind": WORKSPACE_GATE_TIMEOUT_KIND,
                        "did_run": false,
                        "execution_state": codex_code_mode::command_outcome::ExecutionState::NotStarted,
                        "process_exited": false,
                        "exit_code": null,
                        "output_complete": false,
                        "output_reduced": false,
                        "raw_output_artifact_retention_limit_hit": false,
                        "wait_ms": self.wait_ms,
                        "holder_count": self.holder_count,
                        "holder_call_ids": self.holder_call_ids,
                        "output": self.message,
                    }),
                    Some(false),
                )
                .with_code_mode_failure_as_data(),
            ),
        )
    }
}

// Admission is not execution. Leave half the remaining budget for the handler
// within these bounds; do not hide minutes of waiting behind a long poll.
const NESTED_WORKSPACE_GATE_MIN_GRACE: Duration = Duration::from_secs(1);
const NESTED_WORKSPACE_GATE_MAX_GRACE: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
pub(super) enum GateBudget {
    Launch { started: TokioInstant },
    Read(Duration),
    Ordinary,
}

impl GateBudget {
    pub(super) fn for_native(name: Option<&str>) -> Self {
        if name.is_some_and(codex_code_mode::is_command_launch_name) {
            // An interrupted acquisition must not renew the launch's handoff
            // allowance when it retries under the conservative global gate.
            Self::Launch { started: TokioInstant::now() }
        } else if let Some(ms) = name.and_then(codex_code_mode::workspace_read_admission_ms) {
            Self::Read(Duration::from_millis(ms))
        } else {
            Self::Ordinary
        }
    }

    fn grace(self, remaining: Duration) -> Duration {
        let half = remaining / 2;
        let ordinary = half.clamp(NESTED_WORKSPACE_GATE_MIN_GRACE, NESTED_WORKSPACE_GATE_MAX_GRACE);
        match self {
            Self::Launch { .. } => half.min(Duration::from_millis(codex_code_mode::WORKSPACE_HANDOFF_MS)),
            Self::Read(admission) => {
                // Leave a dispatch window for the read without shrinking ordinary admission.
                let window = Duration::from_millis(codex_code_mode::NESTED_TOOL_TIMEOUT_GRACE_MS);
                remaining.saturating_sub(window).clamp(ordinary, admission.max(ordinary))
            }
            Self::Ordinary => ordinary,
        }
    }
}

pub(super) async fn acquire_non_cohort_workspace_gate<T>(
    acquire: impl std::future::Future<Output = T>,
    turn_timing_state: &Arc<TurnTimingState>,
    holders: &WorkspaceGlobalHolders,
) -> T {
    let mut acquire = std::pin::pin!(acquire);
    let mut first = true;
    observe_global_workspace_wait(turn_timing_state, std::future::poll_fn(|cx| {
        if !std::mem::take(&mut first) {
            return std::future::Future::poll(acquire.as_mut(), cx);
        }
        let mut state = holders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.cohort_closed = true;
        // Close the old cohort and register with Tokio under the same guard
        // that publishes new cohorts. Return Pending, rather than re-polling
        // here, so even a one-poll suspension reaches the wait observer.
        std::future::Future::poll(acquire.as_mut(), cx)
    })).await
}

async fn observe_global_workspace_wait<T>(
    timing: &Arc<TurnTimingState>,
    acquire: impl std::future::Future<Output = T>,
) -> T {
    let mut acquire = std::pin::pin!(acquire);
    let mut waiter = None;
    crate::tools::tool_dispatch_trace::observe_resource_wait(
        "resource:workspace_global",
        std::future::poll_fn(|cx| {
            let outcome = std::future::Future::poll(acquire.as_mut(), cx);
            if outcome.is_pending() && waiter.is_none() {
                waiter = Some(LifecycleCounterGuard::increment(
                    timing,
                    LifecycleCounter::ParallelGateWaiter,
                ));
            }
            outcome
        }),
    ).await
}


pub(super) async fn acquire_workspace_gate_for_call(
    parallel_execution: Arc<RwLock<()>>,
    workspace_execution: Arc<
        Mutex<
            std::collections::HashMap<
                std::path::PathBuf,
                Weak<crate::scoped_workspace_gate::ScopedWorkspaceGate>,
            >,
        >,
    >,
    admission: WorkspaceAdmissionPlan,
    turn_timing_state: &Arc<TurnTimingState>,
    global_holders: &WorkspaceGlobalHolders,
    call: &ToolCall,
    source: &ToolCallSource,
    budget: GateBudget,
) -> Result<WorkspaceGateGuard, WorkspaceGateTimeout> {
    let started = match budget {
        GateBudget::Launch { started } => started,
        GateBudget::Read(_) | GateBudget::Ordinary => TokioInstant::now(),
    };
    let mut waiting_resource = None;
    let owner = WorkspaceGateCall {
        tool_name: call.tool_name.to_string(),
        call_id: call.call_id.clone(),
    };
    let acquire = WORKSPACE_GATE_CALL.scope(
        owner,
        acquire_workspace_gate_with_additions(
            parallel_execution,
            workspace_execution,
            admission,
            turn_timing_state,
            global_holders,
            &mut waiting_resource,
        ),
    );
    let reason = if let Some(return_bound) =
        crate::unified_exec::nested_poll_bound(source.nested_deadline())
    {
        let grace = budget.grace(return_bound.saturating_duration_since(started));
        let admission_bound = started + grace;
        let bound = return_bound.min(admission_bound);
        // Tokio polls the acquisition before its timer. Drop a racing late
        // grant (and all partial claims) before taking the holder snapshot.
        let granted = if return_bound <= TokioInstant::now() {
            // Short explicit budgets can start inside the return margin.
            // Preserve immediate admission, never wait or cross the hard limit.
            acquire.now_or_never().filter(|_| {
                source.nested_deadline().is_some_and(|deadline| {
                    TokioInstant::now() < TokioInstant::from_std(deadline)
                })
            })
        } else {
            tokio::time::timeout_at(bound, acquire)
                .await
                .ok()
                .filter(|_| TokioInstant::now() < bound)
        };
        if let Some(guard) = granted {
            return Ok(guard);
        }
        if admission_bound < return_bound {
            format!(
                "the {} ms workspace admission grace was exhausted (execution was not started)",
                grace.as_millis()
            )
        } else {
            "the nested deadline's return margin was reached".to_string()
        }
    } else if matches!(source, ToolCallSource::Direct) {
        // Direct calls retain their existing cancellation-only policy.
        return Ok(acquire.await);
    } else {
        // Without a wrapper budget, a nested call may acquire immediately but
        // must not start an unbounded wait. Do not manufacture a new deadline.
        if let Some(guard) = acquire.now_or_never() {
            return Ok(guard);
        }
        "no nested deadline was supplied; refusing an unbounded wait".to_string()
    };
    const HOLDER_LIMIT: usize = 8;
    let (count, holders) = if let Some(resource) = waiting_resource {
        resource.holders(HOLDER_LIMIT)
    } else {
        let holders = global_holders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            holders.holders.len(),
            holders
                .holders
                .iter()
                .take(HOLDER_LIMIT)
                .map(|holder| (**holder).clone())
                .collect(),
        )
    };
    let wait_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let mut message = format!(
        "Tool `{}` (call {}) did not run: workspace gate wait ended after {} ms because {reason}. Gate holders: {count}.",
        call.tool_name,
        call.call_id,
        wait_ms,
    );
    for holder in &holders {
        let mode = if holder.shared { "shared" } else { "exclusive" };
        message.push_str(&format!(
            "\n- `{}` (call {}): {mode}, held for {} ms",
            holder.call.tool_name,
            holder.call.call_id,
            holder.admitted_at.elapsed().as_millis()
        ));
    }
    if count > holders.len() {
        message.push_str(&format!(
            "\n- {} additional holders omitted",
            count - holders.len()
        ));
    } else if count == 0 {
        message.push_str(" No holder remained at the expiry snapshot (admission may also queue behind an earlier waiter).");
    }
    Err(WorkspaceGateTimeout {
        message,
        wait_ms,
        holder_count: count,
        holder_call_ids: holders.iter().map(|h| h.call.call_id.clone()).collect(),
    })
}

async fn acquire_workspace_gate_with_additions(
    parallel_execution: Arc<RwLock<()>>,
    workspace_execution: Arc<
        Mutex<
            std::collections::HashMap<
                std::path::PathBuf,
                Weak<crate::scoped_workspace_gate::ScopedWorkspaceGate>,
            >,
        >,
    >,
    admission: WorkspaceAdmissionPlan,
    turn_timing_state: &Arc<TurnTimingState>,
    global_holders: &WorkspaceGlobalHolders,
    waiting_resource: &mut Option<Arc<crate::scoped_workspace_gate::ScopedWorkspaceGate>>,
) -> WorkspaceGateGuard {
    let WorkspaceAdmissionPlan {
        resource_key,
        native_read_cohort,
        shared_resource,
        supports_parallel,
        workspace_capable,
        native_additions: additions,
    } = admission;
    if native_read_cohort
        && resource_key.is_none()
        && shared_resource
        && supports_parallel
        && workspace_capable
    {
        return WorkspaceGateGuard::ReadCohort {
            _guard: acquire_read_cohort(parallel_execution, turn_timing_state, global_holders)
                .await,
        }
        .attributed(global_holders, false);
    }
    if workspace_tool_may_use_parallel_gate(supports_parallel, workspace_capable) {
        return WorkspaceGateGuard::Shared {
            _guard: acquire_non_cohort_workspace_gate(
                parallel_execution.read_owned(), turn_timing_state, global_holders,
            ).await,
        }
        .attributed(global_holders, true);
    }
    let Some(resource_key) = resource_key.filter(|_| supports_parallel && workspace_capable) else {
        return WorkspaceGateGuard::Exclusive {
            _guard: acquire_non_cohort_workspace_gate(
                parallel_execution.write_owned(), turn_timing_state, global_holders,
            ).await,
        }
        .attributed(global_holders, false);
    };

    // Stop extending the current cohort while the scoped claimant waits for
    // its resource. Its global queue boundary is established after that wait.
    close_read_cohort(global_holders);
    let resource_gate = workspace_resource_gate(workspace_execution.as_ref(), resource_key);
    *waiting_resource = Some(Arc::clone(&resource_gate));
    let resource = if let Some(additions) = additions {
        let _waiter = LifecycleCounterGuard::increment(
            turn_timing_state,
            LifecycleCounter::ParallelGateWaiter,
        );
        WorkspaceResourceGateGuard::Scoped {
            _guard: crate::tools::tool_dispatch_trace::observe_resource_wait(
                "resource:workspace_scoped", additions.acquire(resource_gate),
            ).await,
        }
    } else if shared_resource {
        WorkspaceResourceGateGuard::Shared {
            _guard: match Arc::clone(&resource_gate).try_read_owned() {
                Ok(guard) => guard,
                Err(()) => {
                    let _waiter = LifecycleCounterGuard::increment(
                        turn_timing_state,
                        LifecycleCounter::ParallelGateWaiter,
                    );
                    crate::tools::tool_dispatch_trace::observe_resource_wait(
                        "resource:workspace_scoped", resource_gate.read_owned(),
                    ).await
                }
            },
        }
    } else {
        WorkspaceResourceGateGuard::Exclusive {
            _guard: match Arc::clone(&resource_gate).try_write_owned() {
                Ok(guard) => guard,
                Err(()) => {
                    let _waiter = LifecycleCounterGuard::increment(
                        turn_timing_state,
                        LifecycleCounter::ParallelGateWaiter,
                    );
                    crate::tools::tool_dispatch_trace::observe_resource_wait(
                        "resource:workspace_scoped", resource_gate.write_owned(),
                    ).await
                }
            },
        }
    };
    // Acquire the resource first. If an unknown-resource writer is already
    // queued on the global barrier, Tokio's writer preference lets it run
    // before another same-resource waiter extends the read phase.
    *waiting_resource = None;
    // Resource acquisition may itself have waited while a new cohort started.
    let global = acquire_non_cohort_workspace_gate(
        parallel_execution.read_owned(), turn_timing_state, global_holders,
    ).await;
    WorkspaceGateGuard::ResourceScoped {
        _resource: resource,
        _global: global,
    }
    .attributed(global_holders, true)
}
