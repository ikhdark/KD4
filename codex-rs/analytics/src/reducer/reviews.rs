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
use crate::events::ToolItemFailureKind;
use crate::events::TrackEventRequest;
use crate::option_i64_to_u64;
use codex_app_server_protocol_types::CommandExecutionApprovalDecision;
use codex_app_server_protocol_types::FileChangeApprovalDecision;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::ServerRequest;
use codex_app_server_protocol_types::ServerResponse;

impl ReviewSubjectKind {
    fn subject_name(self) -> &'static str {
        match self {
            Self::CommandExecution => "command_execution",
            Self::FileChange => "apply_patch",
        }
    }
}

pub(crate) fn analytics_review_request(request: &ServerRequest) -> Option<(RequestId, PendingReviewState)> {
    let build = |request_id: &RequestId,
                 (thread_id, turn_id, item_id, started_at_ms): (&str, &str, &str, i64),
                 subject_kind| {
        let started_at_ms = option_i64_to_u64(Some(started_at_ms))?;
        Some((request_id.clone(), PendingReviewState {
            thread_id: thread_id.to_owned(),
            turn_id: turn_id.to_owned(),
            item_id: Some(item_id.to_owned()),
            review_id: user_review_id(request_id),
            subject_kind,
            started_at_ms,
        }))
    };
    match request {
        ServerRequest::CommandExecutionRequestApproval { request_id, params } => build(
            request_id,
            (&params.thread_id, &params.turn_id, &params.item_id, params.started_at_ms),
            ReviewSubjectKind::CommandExecution,
        ),
        ServerRequest::FileChangeRequestApproval { request_id, params } => build(
            request_id,
            (&params.thread_id, &params.turn_id, &params.item_id, params.started_at_ms),
            ReviewSubjectKind::FileChange,
        ),
        _ => None,
    }
}

pub(super) fn item_review_summary_key(pending_review: &PendingReviewState) -> Option<ToolItemKey> {
    Some(ToolItemKey {
        thread_id: pending_review.thread_id.clone(),
        turn_id: pending_review.turn_id.clone(),
        item_id: pending_review.item_id.clone()?,
    })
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

pub(super) fn final_approval_outcome(
    status: ReviewStatus,
    resolution: ReviewResolution,
) -> FinalApprovalOutcome {
    match (status, resolution) {
        (ReviewStatus::Approved, ReviewResolution::SessionApproval) => {
            FinalApprovalOutcome::UserApprovedForSession
        }
        (ReviewStatus::Approved, _) => FinalApprovalOutcome::UserApproved,
        (ReviewStatus::Denied, _) => FinalApprovalOutcome::UserDenied,
        (ReviewStatus::Aborted, _) => FinalApprovalOutcome::UserAborted,
    }
}

fn review_failure_kind(status: ReviewStatus) -> Option<ToolItemFailureKind> {
    match status {
        ReviewStatus::Approved => None,
        ReviewStatus::Aborted => Some(ToolItemFailureKind::ApprovalAborted),
        ReviewStatus::Denied => Some(ToolItemFailureKind::ApprovalDenied),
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
            if !self.pending_reviews.contains_key(request) {
                continue;
            }
            pending = true;
            summary.get_or_insert_with(ItemReviewSummary::default);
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
        if let Some(item_key) = item_review_summary_key(&pending_review) {
            self.record_item_review_summary(
                item_key,
                status,
                resolution,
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
                reviewer: "user",
                trigger: "initial",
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
        status: ReviewStatus,
        resolution: ReviewResolution,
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
        summary.final_approval_outcome = Some(final_approval_outcome(status, resolution));
        summary.final_failure_kind = review_failure_kind(status);
    }
}
