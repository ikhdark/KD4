//! Correlate approval requests, emit review events and summarize outcomes for tool items.

use super::AnalyticsDropSite;
use super::AnalyticsReducer;
use super::ItemReviewSummary;
use super::MAX_PENDING_ANALYTICS_ITEMS;
use super::PendingReviewState;
use super::REDUCER_TARGET;
use super::ToolItemKey;
use super::observed_duration_ms;
use crate::dispatch::DispatchEvents;
use crate::events::CodexReviewEventParams;
use crate::events::CodexReviewEventRequest;
use crate::events::FinalApprovalOutcome;
use crate::events::ReviewResolution;
use crate::events::ReviewStatus;
use crate::events::ReviewSubjectKind;
use crate::events::ReviewTrigger;
use crate::events::Reviewer;
use crate::events::ToolItemFailureKind;
use crate::events::TrackEventRequest;
use crate::option_i64_to_u64;
use codex_app_server_protocol_types::CommandExecutionApprovalDecision;
use codex_app_server_protocol_types::FileChangeApprovalDecision;
use codex_app_server_protocol_types::NetworkPolicyRuleAction;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::ServerRequest;
use codex_app_server_protocol_types::ServerResponse;
use codex_protocol::request_permissions::PermissionGrantScope as CorePermissionGrantScope;
use codex_protocol::request_permissions::RequestPermissionsResponse as CoreRequestPermissionsResponse;

impl ReviewSubjectKind {
    fn subject_name(self) -> &'static str {
        match self {
            Self::CommandExecution => "command_execution",
            Self::NetworkAccess => "network_access",
            Self::FileChange => "apply_patch",
            Self::Permissions => "permissions",
        }
    }
}

pub(crate) fn analytics_review_request(request: &ServerRequest) -> Option<(RequestId, PendingReviewState)> {
    let build = |request_id: &RequestId,
                 (thread_id, turn_id, item_id, started_at_ms): (&str, &str, &str, i64),
                 subject_kind,
                 requested_additional_permissions,
                 requested_network_access,
                 execve_intercept| {
        let started_at_ms = option_i64_to_u64(Some(started_at_ms))?;
        let trigger = if execve_intercept {
            ReviewTrigger::ExecveIntercept
        } else if requested_network_access {
            ReviewTrigger::NetworkPolicyDenial
        } else if requested_additional_permissions {
            ReviewTrigger::SandboxDenial
        } else {
            ReviewTrigger::Initial
        };
        Some((request_id.clone(), PendingReviewState {
            thread_id: thread_id.to_owned(),
            turn_id: turn_id.to_owned(),
            item_id: Some(item_id.to_owned()),
            review_id: user_review_id(request_id),
            subject_kind,
            trigger,
            started_at_ms,
            requested_additional_permissions,
            requested_network_access,
        }))
    };
    match request {
        ServerRequest::CommandExecutionRequestApproval { request_id, params } => {
            let is_network_access_review = params.network_approval_context.is_some();
            let requested_network_access = is_network_access_review
                || params
                    .proposed_network_policy_amendments
                    .as_ref()
                    .is_some_and(|amendments| !amendments.is_empty())
                || params
                    .additional_permissions
                    .as_ref()
                    .and_then(|permissions| permissions.network.as_ref())
                    .and_then(|network| network.enabled)
                    .unwrap_or(false);
            build(
                request_id,
                (&params.thread_id, &params.turn_id, &params.item_id, params.started_at_ms),
                if is_network_access_review {
                    ReviewSubjectKind::NetworkAccess
                } else {
                    ReviewSubjectKind::CommandExecution
                },
                params.additional_permissions.is_some(),
                requested_network_access,
                params.approval_id.is_some(),
            )
        }
        ServerRequest::FileChangeRequestApproval { request_id, params } => build(
            request_id,
            (&params.thread_id, &params.turn_id, &params.item_id, params.started_at_ms),
            ReviewSubjectKind::FileChange,
            params.grant_root.is_some(),
            /*requested_network_access*/ false,
            /*execve_intercept*/ false,
        ),
        ServerRequest::PermissionsRequestApproval { request_id, params } => {
            let requested_network_access = params
                .permissions
                .network
                .as_ref()
                .and_then(|network| network.enabled)
                .unwrap_or(false);
            build(
                request_id,
                (&params.thread_id, &params.turn_id, &params.item_id, params.started_at_ms),
                ReviewSubjectKind::Permissions,
                requested_network_access || params.permissions.file_system.is_some(),
                requested_network_access,
                /*execve_intercept*/ false,
            )
        }
        _ => None,
    }
}

pub(super) fn item_review_summary_key(pending_review: &PendingReviewState) -> Option<ToolItemKey> {
    match pending_review.subject_kind {
        ReviewSubjectKind::CommandExecution
        | ReviewSubjectKind::FileChange
        | ReviewSubjectKind::NetworkAccess => Some(ToolItemKey {
            thread_id: pending_review.thread_id.clone(),
            turn_id: pending_review.turn_id.clone(),
            item_id: pending_review.item_id.clone()?,
        }),
        ReviewSubjectKind::Permissions => None,
    }
}

fn user_review_id(request_id: &RequestId) -> String {
    format!("user:{request_id}")
}

pub(super) fn command_execution_review_result(
    decision: CommandExecutionApprovalDecision,
) -> (ReviewStatus, ReviewResolution) {
    match decision {
        CommandExecutionApprovalDecision::Accept => {
            (ReviewStatus::Approved, ReviewResolution::None)
        }
        CommandExecutionApprovalDecision::AcceptForSession => {
            (ReviewStatus::Approved, ReviewResolution::SessionApproval)
        }
        CommandExecutionApprovalDecision::AcceptWithExecpolicyAmendment { .. } => (
            ReviewStatus::Approved,
            ReviewResolution::ExecPolicyAmendment,
        ),
        CommandExecutionApprovalDecision::ApplyNetworkPolicyAmendment {
            network_policy_amendment,
        } => match network_policy_amendment.action {
            NetworkPolicyRuleAction::Allow => (
                ReviewStatus::Approved,
                ReviewResolution::NetworkPolicyAmendment,
            ),
            NetworkPolicyRuleAction::Deny => (
                ReviewStatus::Denied,
                ReviewResolution::NetworkPolicyAmendment,
            ),
        },
        CommandExecutionApprovalDecision::Decline => (ReviewStatus::Denied, ReviewResolution::None),
        CommandExecutionApprovalDecision::Cancel => (ReviewStatus::Aborted, ReviewResolution::None),
    }
}

pub(super) fn file_change_review_result(
    decision: FileChangeApprovalDecision,
) -> (ReviewStatus, ReviewResolution) {
    match decision {
        FileChangeApprovalDecision::Accept => (ReviewStatus::Approved, ReviewResolution::None),
        FileChangeApprovalDecision::AcceptForSession => {
            (ReviewStatus::Approved, ReviewResolution::SessionApproval)
        }
        FileChangeApprovalDecision::Decline => (ReviewStatus::Denied, ReviewResolution::None),
        FileChangeApprovalDecision::Cancel => (ReviewStatus::Aborted, ReviewResolution::None),
    }
}

pub(super) fn effective_permissions_review_result(
    response: &CoreRequestPermissionsResponse,
) -> (ReviewStatus, ReviewResolution) {
    if response.permissions.is_empty() {
        return (ReviewStatus::Denied, ReviewResolution::None);
    }

    match response.scope {
        CorePermissionGrantScope::Turn => (ReviewStatus::Approved, ReviewResolution::None),
        CorePermissionGrantScope::Session => {
            (ReviewStatus::Approved, ReviewResolution::SessionApproval)
        }
    }
}

pub(super) fn final_approval_outcome(
    reviewer: Reviewer,
    status: ReviewStatus,
    resolution: ReviewResolution,
) -> FinalApprovalOutcome {
    match (reviewer, status, resolution) {
        (Reviewer::User, ReviewStatus::Approved, ReviewResolution::SessionApproval) => {
            FinalApprovalOutcome::UserApprovedForSession
        }
        (Reviewer::User, ReviewStatus::Approved, _) => FinalApprovalOutcome::UserApproved,
        (Reviewer::User, ReviewStatus::Denied, ReviewResolution::NetworkPolicyAmendment) => {
            FinalApprovalOutcome::PolicyForbidden
        }
        (Reviewer::User, ReviewStatus::Denied, _) => FinalApprovalOutcome::UserDenied,
        (Reviewer::User, ReviewStatus::Aborted, _) => FinalApprovalOutcome::UserAborted,
    }
}

pub(super) fn review_failure_kind(
    status: ReviewStatus,
    resolution: ReviewResolution,
    trigger: ReviewTrigger,
) -> Option<ToolItemFailureKind> {
    match (status, resolution, trigger) {
        (ReviewStatus::Approved, _, _) => None,
        (ReviewStatus::Aborted, _, _) => Some(ToolItemFailureKind::ApprovalAborted),
        (ReviewStatus::Denied, ReviewResolution::NetworkPolicyAmendment, _) => {
            Some(ToolItemFailureKind::PolicyForbidden)
        }
        (ReviewStatus::Denied, _, ReviewTrigger::SandboxDenial) => {
            Some(ToolItemFailureKind::SandboxDenied)
        }
        (ReviewStatus::Denied, _, _) => Some(ToolItemFailureKind::ApprovalDenied),
    }
}

impl AnalyticsReducer {
    pub(super) async fn insert_pending_review(
        &mut self,
        request_id: RequestId,
        review: PendingReviewState,
        out: &mut DispatchEvents,
    ) {
        // Seed state before retaining the review, so summary pressure can
        // qualify the turn even if its normal baseline has not arrived yet.
        if self.turn_state(&review.turn_id, out).await.is_none() {
            return;
        }
        if self.pending_reviews.len() >= MAX_PENDING_ANALYTICS_ITEMS
            && !self.pending_reviews.contains_key(&request_id)
        {
            tracing::warn!(target: REDUCER_TARGET, "dropping analytics review correlation at capacity");
            if let Some(turn) = self.turns.get_mut(&review.turn_id) {
                turn.review_history_incomplete = true;
            }
            return;
        }
        self.remove_pending_review(&request_id);
        self.pending_review_ids_by_turn.entry(review.turn_id.clone())
            .or_default().insert(request_id.clone());
        if let Some(key) = item_review_summary_key(&review) {
            self.pending_review_ids_by_item.entry(key).or_default().insert(request_id.clone());
        }
        self.pending_reviews.insert(request_id, review);
    }

    fn remove_pending_review(&mut self, request_id: &RequestId) -> Option<PendingReviewState> {
        let review = self.pending_reviews.remove(request_id)?;
        if let Some(ids) = self.pending_review_ids_by_turn.get_mut(&review.turn_id) {
            ids.remove(request_id);
            if ids.is_empty() {
                self.pending_review_ids_by_turn.remove(&review.turn_id);
            }
        }
        if let Some(key) = item_review_summary_key(&review)
            && let Some(ids) = self.pending_review_ids_by_item.get_mut(&key)
        {
            ids.remove(request_id);
            if ids.is_empty() {
                self.pending_review_ids_by_item.remove(&key);
            }
        }
        self.retirement_dirty = true;
        Some(review)
    }

    pub(super) fn clear_pending_reviews(&mut self, turn_id: &str) {
        if let Some(reviews) = self.pending_review_ids_by_turn.remove(turn_id) {
            for request_id in reviews {
                self.remove_pending_review(&request_id);
            }
        }
    }

    pub(super) fn review_at_tool_terminal(
        &self,
        key: &ToolItemKey,
        mut summary: Option<ItemReviewSummary>,
    ) -> (Option<ItemReviewSummary>, bool) {
        let mut pending = false;
        for request in self.pending_review_ids_by_item.get(key).into_iter().flatten() {
            let Some(review) = self.pending_reviews.get(request) else { continue };
            pending = true;
            let summary = summary.get_or_insert_with(ItemReviewSummary::default);
            summary.requested_additional_permissions |= review.requested_additional_permissions;
            summary.requested_network_access |= review.requested_network_access;
        }
        (summary, pending)
    }

    pub(super) fn ingest_server_response(
        &mut self,
        completed_at_ms: u64,
        response: ServerResponse,
        out: &mut DispatchEvents,
    ) {
        let (request_id, result) = match response {
            ServerResponse::CommandExecutionRequestApproval { request_id, response } => {
                (request_id, command_execution_review_result(response.decision))
            }
            ServerResponse::FileChangeRequestApproval { request_id, response } => {
                (request_id, file_change_review_result(response.decision))
            }
            _ => return,
        };
        self.emit_review_event(&request_id, result, completed_at_ms, out);
    }

    pub(super) fn ingest_effective_permissions_approval_response(
        &mut self,
        completed_at_ms: u64,
        request_id: RequestId,
        response: CoreRequestPermissionsResponse,
        out: &mut DispatchEvents,
    ) {
        self.emit_review_event(
            &request_id,
            effective_permissions_review_result(&response),
            completed_at_ms,
            out,
        );
    }

    pub(super) fn ingest_server_request_aborted(
        &mut self,
        completed_at_ms: u64,
        request_id: RequestId,
        out: &mut DispatchEvents,
    ) {
        self.emit_review_event(
            &request_id,
            (ReviewStatus::Aborted, ReviewResolution::None),
            completed_at_ms,
            out,
        );
    }

    fn emit_review_event(
        &mut self,
        request_id: &RequestId,
        (status, resolution): (ReviewStatus, ReviewResolution),
        completed_at_ms: u64,
        out: &mut DispatchEvents,
    ) {
        let Some(pending_review) = self.remove_pending_review(request_id) else {
            return;
        };
        let reviewer = Reviewer::User;
        if let Some(item_key) = item_review_summary_key(&pending_review) {
            self.record_item_review_summary(
                item_key,
                reviewer,
                status,
                resolution,
                &pending_review,
            );
        }
        let Some((connection_state, thread_state, thread_metadata)) =
            self.thread_context_or_warn(AnalyticsDropSite::review(&pending_review))
        else {
            return;
        };
        out.push(TrackEventRequest::ReviewEvent(CodexReviewEventRequest {
            event_type: "codex_review_event",
            event_params: CodexReviewEventParams {
                thread_id: pending_review.thread_id,
                turn_id: pending_review.turn_id,
                item_id: pending_review.item_id,
                review_id: pending_review.review_id,
                app_server_client: thread_state.app_server_client(connection_state),
                runtime: connection_state.runtime.clone(),
                thread_source: thread_metadata.thread_source.clone(),
                subagent_source: thread_metadata.subagent_source.clone(),
                parent_thread_id: thread_metadata.parent_thread_id.clone(),
                subject_kind: pending_review.subject_kind,
                subject_name: pending_review.subject_kind.subject_name().to_owned(),
                reviewer,
                trigger: pending_review.trigger,
                status,
                resolution,
                started_at_ms: pending_review.started_at_ms,
                completed_at_ms,
                duration_ms: observed_duration_ms(pending_review.started_at_ms, completed_at_ms),
            },
        }));
    }

    fn record_item_review_summary(
        &mut self,
        item_key: ToolItemKey,
        reviewer: Reviewer,
        status: ReviewStatus,
        resolution: ReviewResolution,
        pending_review: &PendingReviewState,
    ) {
        if self
            .turns
            .get(&item_key.turn_id)
            .is_some_and(|turn| turn.emitted)
        {
            return;
        }
        if self.item_review_summaries.get_mut(&item_key).is_none()
            && !self.item_review_summaries.try_insert(item_key.clone(), ItemReviewSummary::default())
        {
            if let Some(turn) = self.turns.get_mut(&item_key.turn_id) {
                turn.review_history_incomplete = true;
            }
            return;
        }
        let Some(summary) = self.item_review_summaries.get_mut(&item_key) else {
            return;
        };
        summary.review_count += 1;
        match reviewer {
            Reviewer::User => summary.user_review_count += 1,
        }
        summary.final_approval_outcome = Some(final_approval_outcome(reviewer, status, resolution));
        summary.final_failure_kind =
            review_failure_kind(status, resolution, pending_review.trigger);
        summary.requested_additional_permissions |= pending_review.requested_additional_permissions;
        summary.requested_network_access |= pending_review.requested_network_access;
    }
}
