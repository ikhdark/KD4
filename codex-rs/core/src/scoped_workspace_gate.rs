//! Admission for native operations with enforced filesystem footprints.
//! Opaque writers exclude everything; readers commute; native mutations commute
//! only with disjoint endpoint/parent claims. Cancelled waiters remove their claims.

mod contention;
mod native_footprint;

pub(crate) use contention::OperationPhase;
pub(crate) use contention::OperationWait;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use tokio::sync::Notify;
pub(crate) use native_footprint::NativeFootprint;

// Scoped only around dispatch admission, including native-addition revalidation.
tokio::task_local! {
    pub(crate) static WORKSPACE_GATE_CALL: WorkspaceGateCall;
}

#[derive(Clone, Debug)]
pub(crate) struct WorkspaceGateCall {
    pub(crate) tool_name: String,
    pub(crate) call_id: String,
}

#[derive(Clone, Debug)]
pub(crate) struct WorkspaceGateHolder {
    pub(crate) call: WorkspaceGateCall,
    pub(crate) admitted_at: tokio::time::Instant,
    pub(crate) shared: bool,
}

impl WorkspaceGateCall {
    pub(crate) fn admitted(&self, shared: bool) -> WorkspaceGateHolder {
        WorkspaceGateHolder {
            call: self.clone(),
            admitted_at: tokio::time::Instant::now(),
            shared,
        }
    }
}

#[derive(Clone, Debug)]
enum Access {
    Read,
    Write,
    Additions(BTreeSet<PathBuf>),
}

impl Access {
    fn conflicts(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Read, Self::Read) => false,
            (Self::Additions(left), Self::Additions(right)) => left.iter().any(|left| {
                right
                    .iter()
                    .any(|right| left.starts_with(right) || right.starts_with(left))
            }),
            _ => true,
        }
    }
}

#[derive(Debug)]
struct Claim {
    identity: Arc<()>,
    access: Access,
    admitted: bool,
    holder: Option<WorkspaceGateHolder>,
    tracked: Option<contention::TrackedClaim>,
}

#[derive(Debug, Default)]
pub(crate) struct ScopedWorkspaceGate {
    claims: Mutex<Vec<Claim>>,
    changed: Notify,
}

#[derive(Debug)]
pub(crate) struct WorkspaceLease {
    gate: Arc<ScopedWorkspaceGate>,
    identity: Arc<()>,
}

impl Drop for WorkspaceLease {
    fn drop(&mut self) {
        let removed = {
            let mut claims = self.gate.claims.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            claims.iter().position(|claim| Arc::ptr_eq(&claim.identity, &self.identity))
                .map(|index| (claims.remove(index), tokio::time::Instant::now()))
        };
        self.gate.changed.notify_waiters();
        if let Some((Claim { tracked: Some(track), holder: Some(holder), .. }, released_at)) = removed {
            track.released(holder.admitted_at, released_at);
        }
    }
}

impl WorkspaceLease {
    pub(crate) fn set_phase(&self, phase: OperationPhase) {
        let mut claims = self.gate.claims.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(track) = claims.iter_mut()
            .find(|claim| Arc::ptr_eq(&claim.identity, &self.identity))
            .and_then(|claim| claim.tracked.as_mut())
        {
            track.phase = phase;
        }
    }
    pub(crate) fn is_exclusive(&self) -> bool {
        self.gate.claims.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter()
            .any(|claim| Arc::ptr_eq(&claim.identity, &self.identity) && matches!(claim.access, Access::Write))
    }

    /// Claims more paths for an operation that already runs. It never waits for them, because two
    /// operations that each hold a claim could then wait for each other. False if one is held.
    pub(crate) fn try_extend(&self, more: &NativeFootprint) -> bool {
        let mut claims = self.gate.claims.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(index) = claims.iter().position(|claim| Arc::ptr_eq(&claim.identity, &self.identity)) else {
            return false;
        };
        let held = match &claims[index].access {
            Access::Write => return true,
            Access::Read => return false,
            Access::Additions(held) => held,
        };
        let access = Access::Additions(held.union(more.resources()).cloned().collect());
        let is_held = claims.iter().enumerate()
            .any(|(other, claim)| other != index && claim.admitted && access.conflicts(&claim.access));
        if !is_held {
            claims[index].access = access;
        }
        !is_held
    }

    pub(crate) fn downgrade(self) -> Self {
        {
            let mut claims = self
                .gate
                .claims
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(claim) = claims
                .iter_mut()
                .find(|claim| Arc::ptr_eq(&claim.identity, &self.identity))
                && matches!(claim.access, Access::Write)
            {
                claim.access = Access::Read;
                if let Some(holder) = claim.holder.as_mut() {
                    holder.shared = true;
                }
            }
        }
        self.gate.changed.notify_waiters();
        self
    }

}

impl ScopedWorkspaceGate {
    pub(crate) fn holders(&self, limit: usize) -> (usize, Vec<WorkspaceGateHolder>) {
        let claims = self
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let holders = claims.iter().filter_map(|claim| claim.holder.as_ref());
        (
            holders.clone().count(),
            holders.take(limit).cloned().collect(),
        )
    }

    pub(crate) async fn write_tracked(self: Arc<Self>, wait: &mut OperationWait) -> WorkspaceLease {
        self.acquire(Access::Write, Some(wait)).await
    }

    async fn acquire(self: Arc<Self>, access: Access, wait: Option<&mut OperationWait>) -> WorkspaceLease {
        match wait {
            Some(wait) => crate::tools::tool_dispatch_trace::observe_resource_wait(
                "resource:workspace_scoped", self.queue(access, Some(wait)),
            ).await,
            None => self.queue(access, None).await,
        }
    }

    async fn queue(self: Arc<Self>, access: Access, mut wait: Option<&mut OperationWait>) -> WorkspaceLease {
        let lease = WorkspaceLease {
            gate: Arc::clone(&self),
            identity: Arc::new(()),
        };
        self.claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Claim {
                identity: Arc::clone(&lease.identity),
                access,
                admitted: false,
                holder: None,
                tracked: wait.as_deref().map(OperationWait::claim),
            });
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            // Register before inspecting state so release cannot be lost
            // between that inspection and awaiting the notification.
            changed.as_mut().enable();
            {
                let mut claims = self
                    .claims
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // Only this lease's Drop removes its claim, and the lease is
                // still owned by this future until admission or cancellation.
                #[expect(
                    clippy::expect_used,
                    reason = "the live lease exclusively owns claim removal"
                )]
                let index = claims
                    .iter()
                    .position(|claim| Arc::ptr_eq(&claim.identity, &lease.identity))
                    .expect("live admission owns its claim");
                // A later disjoint request may pass, but never a conflicting
                // request ahead of an older waiter (including an opaque writer).
                let mut conflicts = claims.iter().enumerate().filter(|(other_index, other)| {
                    *other_index != index
                        && (other.admitted || *other_index < index)
                        && claims[index].access.conflicts(&other.access)
                }).peekable();
                if conflicts.peek().is_some() {
                    if let Some(wait) = wait.as_deref_mut() {
                        wait.blocked(index, conflicts);
                    }
                } else {
                    claims[index].admitted = true;
                    claims[index].holder = WORKSPACE_GATE_CALL
                        .try_with(|call| {
                            call.admitted(matches!(claims[index].access, Access::Read))
                        })
                        .ok();
                    return lease;
                }
            }
            changed.await;
        }
    }

    fn try_acquire(self: Arc<Self>, access: Access) -> Result<WorkspaceLease, ()> {
        let mut claims = self
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if claims.iter().any(|claim| access.conflicts(&claim.access)) {
            return Err(());
        }
        let identity = Arc::new(());
        let holder = WORKSPACE_GATE_CALL
            .try_with(|call| call.admitted(matches!(access, Access::Read)))
            .ok();
        claims.push(Claim {
            identity: Arc::clone(&identity),
            access,
            admitted: true,
            holder,
            tracked: None,
        });
        Ok(WorkspaceLease {
            gate: Arc::clone(&self),
            identity,
        })
    }

    pub(crate) async fn read_owned(self: Arc<Self>) -> WorkspaceLease {
        self.acquire(Access::Read, None).await
    }

    pub(crate) async fn write_owned(self: Arc<Self>) -> WorkspaceLease {
        self.acquire(Access::Write, None).await
    }

    pub(crate) fn try_read_owned(self: Arc<Self>) -> Result<WorkspaceLease, ()> {
        self.try_acquire(Access::Read)
    }

    pub(crate) fn try_write_owned(self: Arc<Self>) -> Result<WorkspaceLease, ()> {
        self.try_acquire(Access::Write)
    }

}
