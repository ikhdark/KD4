//! Owns how start, error, abort or completion events change a turn's status.

use std::collections::HashMap;

use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::Turn;
use codex_app_server_protocol_types::TurnError;
use codex_app_server_protocol_types::TurnItemsView;
use codex_app_server_protocol_types::TurnStatus;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol::protocol::TurnStartedEvent;

use super::PendingTurn;
use super::ThreadHistoryBuilder;

pub fn turn_abort_status(reason: &TurnAbortReason) -> TurnStatus {
    match reason {
        TurnAbortReason::InternalError | TurnAbortReason::ProcessLost => TurnStatus::Failed,
        TurnAbortReason::Interrupted
        | TurnAbortReason::Replaced
        | TurnAbortReason::ReviewEnded
        | TurnAbortReason::BudgetLimited
        | TurnAbortReason::SessionShutdown => TurnStatus::Interrupted,
    }
}

/// A turn that reported an error ends as failed even when its completion carries none.
/// Returns the error to show, the completion's own first.
pub fn turn_completion_outcome<E>(
    completion_error: Option<E>,
    earlier_error: Option<E>,
) -> (TurnStatus, Option<E>) {
    match completion_error.or(earlier_error) {
        Some(error) => (TurnStatus::Failed, Some(error)),
        None => (TurnStatus::Completed, None),
    }
}

/// Acknowledges an accepted start without claiming observed timestamps or loaded items.
pub fn turn_start_acknowledgment(turn_id: String) -> Turn {
    Turn {
        id: turn_id,
        items: Vec::new(),
        items_view: TurnItemsView::NotLoaded,
        error: None,
        status: TurnStatus::InProgress,
        started_at: None,
        completed_at: None,
        duration_ms: None,
        timing: None,
        surfaced_result: None,
    }
}

pub fn turn_error_from_event(payload: ErrorEvent) -> TurnError {
    TurnError {
        message: payload.message,
        codex_error_info: payload.codex_error_info.map(Into::into),
        additional_details: None,
    }
}

impl ThreadHistoryBuilder {
    pub(super) fn handle_error(&mut self, payload: &ErrorEvent) {
        if !payload.affects_turn_status() {
            return;
        }
        if let Some(pending) = self.current_turn.as_mut() {
            // An explicit abort already closed this turn; it stays current only
            // to collect late items. As after `turn_complete`, a later unscoped
            // error belongs to another request (for example, a rejected
            // follow-up turn start) and must not relabel the aborted outcome.
            if pending.closed_by_abort {
                return;
            }
            pending.turn.status = TurnStatus::Failed;
            if !self.omit_page_payloads {
                pending.turn.error = Some(turn_error_from_event(payload.clone()));
            }
            self.record_changed_turn(self.turns.len());
        }
    }

    pub(super) fn handle_turn_aborted(&mut self, payload: &TurnAbortedEvent) {
        if payload.turn_id.is_none() && payload.reason != TurnAbortReason::ProcessLost {
            self.implicit_raw_boundaries.inputs.clear();
        }
        // Only an open occurrence may inherit an unscoped legacy abort.
        let index = match payload.turn_id.as_deref() {
            Some(id) => self.turn_index(id),
            None => self.current_turn.as_ref().filter(|pending| !pending.closed_by_abort)
                .map(|_| self.turns.len()),
        };
        let Some(index) = index else { return };
        self.record_changed_turn(index);
        let turn = if index == self.turns.len() {
            let pending = self.current_turn.as_mut().unwrap_or_else(|| unreachable!("active abort owner"));
            pending.closed_by_abort = true;
            &mut pending.turn
        } else {
            &mut self.turns[index]
        };
        turn.status = turn_abort_status(&payload.reason);
        if turn.status != TurnStatus::Failed {
            turn.error = None;
        }
        turn.completed_at = payload.completed_at;
        turn.duration_ms = payload.duration_ms;
        turn.timing = (!self.omit_page_payloads)
            .then(|| payload.timing.as_deref().cloned())
            .flatten();
        turn.surfaced_result = None;
        // A process loss can bypass the core paired-lifecycle close. Mirror
        // its unreported wait outcome without inventing child statuses.
        for (position, item) in turn.items.iter_mut().enumerate() {
            if let ThreadItem::CollabAgentToolCall {
                tool: codex_app_server_protocol_types::CollabAgentTool::Wait,
                status,
                ..
            } = item
                && *status == codex_app_server_protocol_types::CollabAgentToolCallStatus::InProgress
            {
                *status = codex_app_server_protocol_types::CollabAgentToolCallStatus::Failed;
                if let Some(changes) = self.active_change_set.as_mut() {
                    changes.changed_items.insert((index, position));
                }
            }
        }
    }

    pub(super) fn handle_turn_started(&mut self, payload: &TurnStartedEvent) {
        self.implicit_raw_boundaries.inputs.clear();
        self.finish_current_turn();
        self.ambiguous_turn_ids |= self.finished_turn_indexes.contains_key(&payload.turn_id);
        let turn = self.new_turn(
            payload.turn_id.clone(),
            TurnStatus::InProgress,
            payload.started_at,
            /*opened_explicitly*/ true,
        );
        self.record_changed_turn(self.turns.len());
        self.current_turn = Some(turn);
    }

    pub(super) fn close_turn(&mut self, turn_id: &str) -> Option<usize> {
        // Resolve first: a reused ID must close the active occurrence rather
        // than the earliest retained one.
        let index = self.turn_index(turn_id)?;
        if index == self.turns.len() {
            self.finish_current_turn();
        }
        Some(index)
    }

    pub(super) fn handle_turn_complete(&mut self, payload: &TurnCompleteEvent) {
        let Some(index) = self.close_turn(&payload.turn_id) else { return };
        let turn = &mut self.turns[index];
        // A page replay keeps that a turn failed but not the error itself.
        let completion_error = payload.error.as_ref().map(|error| {
            (!self.omit_page_payloads).then(|| turn_error_from_event(error.clone()))
        });
        let earlier_error = (turn.status == TurnStatus::Failed).then(|| turn.error.take());
        let (status, error) = turn_completion_outcome(completion_error, earlier_error);
        if status == TurnStatus::Failed || turn.status != TurnStatus::Interrupted {
            turn.status = status;
        }
        turn.error = error.flatten();
        turn.completed_at = payload.completed_at;
        turn.duration_ms = payload.duration_ms;
        turn.timing = (!self.omit_page_payloads)
            .then(|| payload.timing.as_deref().cloned())
            .flatten();
        turn.surfaced_result = (!self.omit_page_payloads)
            .then(|| payload.surfaced_result.clone())
            .flatten();
        self.record_changed_turn(index);
    }

    pub(super) fn finish_current_turn(&mut self) {
        if let Some(pending) = self.current_turn.take() {
            let position = self.turns.len();
            self.finished_turn_indexes.entry(pending.turn.id.clone()).or_default().push(position);
            self.finished_item_indexes.push(pending.item_indexes);
            self.turns.push(pending.turn);
        }
    }

    pub(super) fn new_turn(
        &self,
        id: String,
        status: TurnStatus,
        started_at: Option<i64>,
        opened_explicitly: bool,
    ) -> PendingTurn {
        PendingTurn {
            turn: Turn {
                id,
                items: Vec::new(),
                items_view: TurnItemsView::Full,
                error: None,
                status,
                started_at,
                completed_at: None,
                duration_ms: None,
                timing: None,
                surfaced_result: None,
            },
            item_indexes: HashMap::new(),
            opened_explicitly,
            closed_by_abort: false,
            rollout_start_index: self.current_rollout_index,
        }
    }
}

impl ThreadHistoryBuilder {
    pub(super) fn handle_imported_turn_closed(&mut self, payload: &codex_protocol::protocol::TurnCompleteEvent) {
        if let Some(index) = self.close_turn(&payload.turn_id) {
            // The stable wire status stays `completed`; completion facts
            // the imported source never asserted remain absent.
            let turn = &mut self.turns[index];
            turn.status = TurnStatus::Completed;
            turn.error = None;
            turn.completed_at = None;
            turn.duration_ms = None;
            turn.timing = None;
            turn.surfaced_result = None;
            self.record_changed_turn(index);
        }
    }
}
