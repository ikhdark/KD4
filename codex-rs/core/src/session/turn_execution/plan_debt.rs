//! Holds the published plan that this turn's completion decisions rely on.

use super::TurnExecutionControl;
use crate::plan_store::PlanExecutionSnapshot;

impl TurnExecutionControl {
    pub(crate) fn with_active_plan(mut self, plan: Option<PlanExecutionSnapshot>) -> Self {
        self.refresh_plan(plan);
        self.plan_updated_since_input = false;
        self.inherit_blocks();
        self
    }

    /// New instructions may supply what a step was blocked on, so an earlier block says nothing about them.
    pub(super) fn inherit_blocks(&mut self) {
        self.inherited_blocks = self.plan.as_ref().map(PlanExecutionSnapshot::blocked_steps).unwrap_or_default();
    }

    /// Called at the settlement boundary, after publication tasks have settled.
    /// Tool observation ordinals never choose the authoritative checklist.
    pub(crate) fn refresh_plan(&mut self, plan: Option<PlanExecutionSnapshot>) {
        if self.plan != plan {
            self.plan_revision = self.plan_revision.saturating_add(1);
            // Explanation-only edits do not make an inherited checklist current.
            if self.plan.as_ref().map(|plan| &plan.progress_revision)
                != plan.as_ref().map(|plan| &plan.progress_revision)
            {
                self.plan_updated_since_input = plan.is_some();
                self.step_rounds = 0;
            }
        }
        self.plan = plan;
    }

    /// Owner-derived checklist accounting only, never proof of task completion.
    pub(crate) fn plan_completed(&self) -> bool {
        self.plan_updated_since_input
            && self
                .plan
                .as_ref()
                .is_some_and(|plan| plan.has_steps && plan.obligations.unresolved.is_empty())
    }

    pub(crate) fn unresolved_plan(&self) -> Option<&PlanExecutionSnapshot> {
        // Task debt survives resume and steering even without a plan edit.
        self.plan
            .as_ref()
            .filter(|plan| !plan.obligations.unresolved.is_empty())
    }

    /// The open plan that an answer has to wait for. When all that is open was reported as blocked
    /// since the last instructions, or waits for that, another request could not finish any of it.
    pub(crate) fn actionable_plan(&self) -> Option<&PlanExecutionSnapshot> {
        self.unresolved_plan().filter(|plan| {
            !plan.only_blocked_work() || !plan.blocked_steps().is_disjoint(&self.inherited_blocks)
        })
    }

    pub(crate) fn plan_snapshot(&self) -> Option<&PlanExecutionSnapshot> {
        self.plan.as_ref()
    }
}
