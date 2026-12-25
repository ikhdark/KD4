//! Owns how an open wait ends before it has progress to deliver: new input, its deadline or cancellation.

use std::sync::Arc;

use codex_agent_task_store::WakeEventId;
use serde_json::Value as JsonValue;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::FunctionCallError;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

use super::activity::AgentWaitInput;
use super::activity::WaitOutcome;
use super::activity::deadline_elapsed;
use super::activity::wait_until_deadline;
use super::result::WaitAgentResult;
use super::result::input_only_result;
use super::result::nudge_sentence;
use super::result::wait_cancelled;

/// Why a step stopped the wait instead of finishing.
pub(super) enum EndedWait {
    /// The wait is over and the caller receives this result.
    Returned(Box<WaitAgentResult>),
    Failed(FunctionCallError),
}

impl From<FunctionCallError> for EndedWait {
    fn from(error: FunctionCallError) -> Self {
        Self::Failed(error)
    }
}

impl EndedWait {
    pub(super) fn into_result(self) -> Result<WaitAgentResult, FunctionCallError> {
        match self {
            Self::Returned(result) => Ok(*result),
            Self::Failed(error) => Err(error),
        }
    }
}

/// One admitted wait, with everything its result must still report however it ends.
pub(super) struct OpenWait<'a> {
    pub(super) session: &'a Arc<Session>,
    pub(super) turn: &'a Arc<TurnContext>,
    pub(super) cancellation_token: &'a CancellationToken,
    pub(super) deadline: Option<Instant>,
    pub(super) wait_started: Instant,
    pub(super) input: AgentWaitInput<'a>,
    pub(super) previous_delivery: Option<JsonValue>,
    pub(super) folded_admission_events: usize,
    pub(super) folded_completion_events: usize,
    /// Nudges sent while an explicit timeout keeps the wait open are reported by
    /// whichever result ends it, including an input-only exit.
    pub(super) nudged_assignment_ids: Vec<String>,
}

impl OpenWait<'_> {
    pub(super) fn input_only(&self, outcome: WaitOutcome, cursor: Option<WakeEventId>) -> EndedWait {
        let mut result = input_only_result(self.turn, outcome, cursor, self.wait_started);
        result.previous_delivery = self.previous_delivery.clone();
        EndedWait::Returned(Box::new(result))
    }

    pub(super) fn timed_out(&self, cursor: Option<WakeEventId>) -> EndedWait {
        let mut result = input_only_result(self.turn, WaitOutcome::TimedOut, cursor, self.wait_started);
        result.previous_delivery = self.previous_delivery.clone();
        result.append_fold_notes(self.folded_admission_events, self.folded_completion_events);
        EndedWait::Returned(Box::new(result))
    }

    /// Work that finishes after the cutoff is not delivered.
    pub(super) fn checkpoint(&self, cursor: Option<WakeEventId>) -> Result<(), EndedWait> {
        if self.deadline.is_some() {
            if self.cancellation_token.is_cancelled() {
                return Err(wait_cancelled().into());
            }
            if deadline_elapsed(self.deadline) {
                return Err(self.timed_out(cursor));
            }
        }
        Ok(())
    }

    /// Run one step of the wait unless input, the deadline or cancellation comes first.
    pub(super) async fn before_delivery<T>(
        &mut self,
        step: impl Future<Output = T>,
        cursor: Option<WakeEventId>,
    ) -> Result<T, EndedWait> {
        tokio::select! {
            biased;
            _ = self.cancellation_token.cancelled() => Err(wait_cancelled().into()),
            outcome = self.input.next() => {
                self.checkpoint(cursor)?;
                Err(self.input_only(outcome, cursor))
            },
            _ = wait_until_deadline(self.deadline) => Err(self.timed_out(cursor)),
            result = step => {
                self.checkpoint(cursor)?;
                Ok(result)
            },
        }
    }

    pub(super) async fn pending_input(
        &mut self,
        cursor: Option<WakeEventId>,
    ) -> Result<Option<WaitOutcome>, EndedWait> {
        if self.deadline.is_some() {
            tokio::select! {
                biased;
                _ = self.cancellation_token.cancelled() => Err(wait_cancelled().into()),
                _ = wait_until_deadline(self.deadline) => Err(self.timed_out(cursor)),
                outcome = self.input.current() => {
                    self.checkpoint(cursor)?;
                    Ok(outcome)
                },
            }
        } else {
            Ok(self.input.current().await)
        }
    }

    pub(super) async fn stop_for_input(&mut self, cursor: Option<WakeEventId>) -> Result<(), EndedWait> {
        match self.pending_input(cursor).await? {
            Some(outcome) => Err(self.input_only(outcome, cursor)),
            None => Ok(()),
        }
    }

    /// Input-only exits, including timeout during delivery preparation,
    /// may not yet carry the nudges already sent during maintenance.
    pub(super) fn report_sent_nudges(&mut self, result: &mut WaitAgentResult) {
        if !self.nudged_assignment_ids.is_empty() && result.nudged_assignment_ids.is_empty() {
            result
                .message
                .push_str(&nudge_sentence(&self.nudged_assignment_ids));
            result.nudged_assignment_ids = std::mem::take(&mut self.nudged_assignment_ids);
        }
    }
}
