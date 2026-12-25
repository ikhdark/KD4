//! Track and interrupt only agent branches owned by a failed or interrupted turn.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;

use crate::agent::control::FollowupTurn;
use crate::session::turn_context::TurnContext;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;

use super::Session;
use super::TurnTerminalOutcome;

/// Only a confirmed Stop consumes its exact target. Drop releases the claim
/// after cancellation, discovery failure or unconfirmed interrupt delivery.
struct FailedTurnStopClaim<'a> {
    remembered: &'a std::sync::Mutex<FailedTurnStops>,
    turn_id: &'a str,
    needs_retry: bool,
    include_spawn_branch: bool,
}

impl Drop for FailedTurnStopClaim<'_> {
    fn drop(&mut self) {
        let mut targets = self
            .remembered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(target) = targets.get_mut(self.turn_id) else {
            return;
        };
        if self.needs_retry || (target.include_spawn_branch && !self.include_spawn_branch) {
            target.in_flight = false;
        } else {
            targets.shift_remove(self.turn_id);
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum ChildFailure {
    #[error("not_attempted_before_deadline")]
    NotAttempted,
    #[error("timed_out")]
    TimedOut,
    #[error("failed")]
    Failed,
}

/// Bounded, caller-owned fanout. All attempts share the original deadline,
/// including children waiting for a fanout slot. Identity order is stable.
async fn collect_child_outcomes<F: Future<Output = codex_protocol::error::Result<bool>>>(
    mut children: Vec<codex_protocol::ThreadId>,
    deadline: tokio::time::Instant,
    observe: impl Fn(codex_protocol::ThreadId) -> F,
) -> Vec<(codex_protocol::ThreadId, Result<bool, ChildFailure>)> {
    children.sort_unstable_by_key(ToString::to_string);
    children.dedup();
    let mut outcomes = futures::stream::iter(children.into_iter().map(|id| {
        let observe = &observe;
        async move {
            let outcome = if tokio::time::Instant::now() >= deadline {
                Err(ChildFailure::NotAttempted)
            } else {
                tokio::time::timeout_at(deadline, observe(id))
                    .await
                    .map_err(|_| ChildFailure::TimedOut)
                    .and_then(|result| result.map_err(|_| ChildFailure::Failed))
            };
            (id, outcome)
        }
    }))
    .buffer_unordered(16)
    .collect::<Vec<_>>()
    .await;
    outcomes.sort_unstable_by_key(|(id, _)| id.to_string());
    outcomes
}

/// Failures after which a turn's agents are still interrupted: the turn
/// worker itself broke, the sandbox failed, or the provider refused the
/// request. A refused request also carries policy refusals (`invalid_prompt`,
/// `bio_policy`, `content_policy_violation`) that this client cannot tell
/// apart from other rejected requests. Every other failure leaves them running.
pub(super) fn failed_turn_stops_agents(error: &ErrorEvent, outcome: &TurnTerminalOutcome) -> bool {
    matches!(outcome, TurnTerminalOutcome::WorkerJoinFailed(_))
        || matches!(
            error.codex_error_info,
            Some(
                CodexErrorInfo::CyberPolicy
                    | CodexErrorInfo::SandboxError
                    | CodexErrorInfo::BadRequest
            )
        )
}

const FAILED_TURN_NOTICE: &str = "This turn ended on an error, so it will not read results from agents.";

impl Session {
    fn agent_notice_label(&self, thread_id: codex_protocol::ThreadId) -> String {
        self.services
            .agent_control
            .get_agent_metadata(thread_id)
            .and_then(|metadata| metadata.agent_path)
            .map_or_else(|| thread_id.to_string(), |path| path.as_str().to_string())
    }

    async fn queued_agent_results_notice(&self, deadline: tokio::time::Instant) -> String {
        // A storage-backed mailbox lock may outlive the interrupt budget.
        // Missing a preview must not delay or change the stop disposition.
        let Ok(authors) = tokio::time::timeout_at(deadline, self.input_queue.pending_mailbox_authors()).await else {
            return " Queued agent messages could not be checked before the deadline.".into();
        };
        let mut queued = Vec::new();
        for author in authors {
            let author = author.as_str().to_string();
            if !queued.contains(&author) {
                queued.push(author);
            }
        }
        if queued.is_empty() {
            return String::new();
        }
        format!(
            " Messages from {} are queued for the next eligible turn.",
            crate::session::turn_execution::bounded_path_list(&queued)
        )
    }

    /// A failed turn is not restarted, and completions from the agents it
    /// started do not wake it, so agents still running would spend tokens on
    /// results no turn reads. Interrupt them (they keep their work and can be
    /// resumed) and tell the user which results wait for the next message.
    /// Only the failures named by `failed_turn_stops_agents` take this path.
    pub(crate) async fn interrupt_spawned_agents_after_failed_turn(
        &self,
        turn_context: &TurnContext,
    ) -> Vec<String> {
        self.interrupt_turn_owned_agents(turn_context, true).await
    }

    /// Ordinary failures leave existing work intact. Completions cannot
    /// restart this turn. Unread durable mail can be restored independently
    /// of the task's sealed receipt and the in-memory stop target.
    pub(super) async fn leave_spawned_agents_running_after_failed_turn(&self, turn_context: &TurnContext) {
        let control = &self.services.agent_control;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let mut running = Vec::new();
        let mut unlisted = false;
        match tokio::time::timeout_at(
            deadline,
            control.list_turn_owned_agent_subtree(self.thread_id, &turn_context.sub_id),
        )
        .await
        {
            Ok(Ok(subtree)) => {
                let children = subtree.into_keys().collect();
                for (thread_id, outcome) in
                    collect_child_outcomes(children, deadline, |id| control.spawn_child_running(id))
                    .await
                {
                    match outcome {
                        Ok(true) => running.push(self.agent_notice_label(thread_id)),
                        Ok(false) => {}
                        Err(_) => unlisted = true,
                    }
                }
            }
            _ => unlisted = true,
        }
        let followup_work = turn_context.followup_owner().has_work();
        if !running.is_empty() || unlisted || followup_work {
            self.remember_failed_turn_stop_target(turn_context);
        }
        let queued = self.queued_agent_results_notice(deadline).await;
        if running.is_empty() && queued.is_empty() && !unlisted && !followup_work {
            return;
        }
        let mut message = FAILED_TURN_NOTICE.to_string();
        if !running.is_empty() {
            message.push_str(&format!(
                " Agents with work still in progress: {}. This failure did not request new work. You can request a stop for this turn while this session is open.",
                crate::session::turn_execution::bounded_path_list(&running)
            ));
        }
        if unlisted {
            message.push_str(
                " Some agent statuses were unavailable. Any running agents were left running; you can request a stop for this turn while this session is open.",
            );
        }
        if followup_work {
            message.push_str(
                " Previously requested follow-ups may still run. A stop request for this turn revokes their pending wakes and targets only their associated running turns.",
            );
        }
        message.push_str(&queued);
        message.push_str(
            " Completions do not restart the failed turn. Unread saved messages can return after a restart; recorded messages are not replayed as new. For missing results, use agent_team/list and agent_task/get with the original assignment and attempt.",
        );
        self.send_terminal_record_warning(&turn_context.sub_id, message)
            .await;
    }

    fn remember_failed_turn_stop_target(&self, turn: &TurnContext) {
        self.remember_owned_stop_target(&turn.sub_id, &turn.followup_owner(), /*include_spawn_branch*/ true);
    }

    pub(super) fn remember_owned_stop_target(
        &self,
        turn_id: &str,
        followup_owner: &Arc<FollowupTurn>,
        include_spawn_branch: bool,
    ) {
        self.agents_left_running_by_failed_turn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(turn_id.to_owned())
            .and_modify(|target| target.include_spawn_branch |= include_spawn_branch)
            .or_insert_with(|| FailedTurnStop {
                in_flight: false,
                followup_owner: Arc::clone(followup_owner),
                include_spawn_branch,
            });
    }

    /// Stop request for agents a failed or interrupted turn may have left running. With a turn
    /// id it applies only to that turn. Returns whether such a turn was
    /// remembered; the agents may already have finished.
    pub(crate) async fn interrupt_agents_left_running_by_failed_turn(
        &self,
        expected_turn_id: Option<&str>,
    ) -> bool {
        let remembered = &self.agents_left_running_by_failed_turn;
        let (turn_id, followup_owner, include_spawn_branch) = {
            let mut targets = remembered
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let target = match expected_turn_id {
                Some(expected) => targets.get_full_mut(expected).map(|(_, id, target)| (id, target)),
                None => targets.last_mut(),
            };
            let Some((turn_id, target)) = target else {
                return false;
            };
            if target.in_flight {
                return true;
            }
            target.in_flight = true;
            let owner = Arc::clone(&target.followup_owner);
            owner.seal();
            (turn_id.clone(), owner, target.include_spawn_branch)
        };
        let mut claim = FailedTurnStopClaim {
            remembered,
            turn_id: &turn_id,
            needs_retry: true,
            include_spawn_branch,
        };
        let (_, message, needs_retry) = self
            .interrupt_agents_owned_by_turn(
                &turn_id,
                &followup_owner,
                include_spawn_branch,
                "A stop was requested for agents owned by this turn.",
            )
            .await;
        claim.needs_retry = needs_retry;
        drop(claim);
        if let Some(message) = message {
            self.send_terminal_record_warning(&turn_id, message).await;
        }
        true
    }

    pub(super) async fn interrupt_turn_owned_agents(
        &self,
        turn_context: &TurnContext,
        failed: bool,
    ) -> Vec<String> {
        let (interrupted, message, needs_retry) = self
            .interrupt_agents_owned_by_turn(
                &turn_context.sub_id,
                &turn_context.followup_owner(),
                /*include_spawn_branch*/ true,
                if failed {
                    FAILED_TURN_NOTICE
                } else {
                    "Cancellation was requested for this turn and its owned agents."
                },
            )
            .await;
        if needs_retry {
            self.remember_failed_turn_stop_target(turn_context);
        }
        if let Some(message) = message {
            self.send_terminal_record_warning(&turn_context.sub_id, message)
                .await;
        }
        interrupted
    }

    pub(super) async fn interrupt_agents_owned_by_turn(
        &self,
        turn_id: &str,
        followup_owner: &FollowupTurn,
        include_spawn_branch: bool,
        lead: &str,
    ) -> (Vec<String>, Option<String>, bool) {
        followup_owner.seal();
        let control = &self.services.agent_control;
        // One owned budget covers discovery, status reads and independent
        // queues. Dropping this future cancels all outstanding attempts; no
        // detached task can enqueue a late or duplicate interrupt.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let mut interrupted = Vec::new();
        let mut unconfirmed = Vec::new();
        let mut exact = std::collections::HashMap::<_, Vec<_>>::new();
        for (child, child_turn, wake) in followup_owner.started_wakes() {
            exact.entry(child).or_default().push((child_turn, wake));
        }
        let discovery = tokio::time::timeout_at(
            deadline,
            control.list_turn_owned_agent_subtree(self.thread_id, turn_id),
        );
        // Exact follow-ups don't depend on graph I/O. A slow or failed legacy
        // discovery must not consume their delivery budget.
        let exact_delivery = collect_child_outcomes(
            exact.keys().copied().collect(),
            deadline,
            |id| {
                let targets = &exact[&id];
                async move {
                    let mut failure = None;
                    for (child_turn, wake) in targets {
                        match control.interrupt_followup_turn(id, child_turn, wake).await {
                            Ok(true) => return Ok(true),
                            Ok(false) => {}
                            Err(error) => failure = Some(error),
                        }
                    }
                    failure.map_or(Ok(false), Err)
                }
            },
        );
        let spawn_delivery = async {
            if !include_spawn_branch {
                return Ok(Vec::new());
            }
            let subtree = match discovery.await {
                Ok(Ok(subtree)) => subtree,
                Ok(Err(_)) => return Err("descendant discovery failed"),
                Err(_) => return Err("descendant discovery timed out; children were not enumerated"),
            };
            let children = subtree.keys().copied().collect();
            Ok(collect_child_outcomes(children, deadline, |id| {
                control.interrupt_spawn_owned_agent(id, subtree[&id])
            }).await)
        };
        let (exact_outcomes, spawn_outcomes) = tokio::join!(exact_delivery, spawn_delivery);
        let spawn_outcomes = spawn_outcomes.unwrap_or_else(|failure| {
            unconfirmed.push(failure.to_string());
            Vec::new()
        });
        for (thread_id, outcome) in exact_outcomes.into_iter().chain(spawn_outcomes) {
            match outcome {
                Ok(true) => interrupted.push(self.agent_notice_label(thread_id)),
                Ok(false) => {}
                Err(error) => unconfirmed.push(format!("{} ({error})", self.agent_notice_label(thread_id))),
            }
        }
        let queued = self.queued_agent_results_notice(deadline).await;
        let needs_retry = !unconfirmed.is_empty();
        if interrupted.is_empty() && queued.is_empty() && !needs_retry {
            return (interrupted, None, false);
        }
        let mut message = lead.to_string();
        if !interrupted.is_empty() {
            message.push_str(&format!(
                " Enqueued interrupt requests for agents it started or reused: {}. This does not confirm they have stopped. They keep their work and can be resumed.",
                crate::session::turn_execution::bounded_path_list(&interrupted)
            ));
        }
        if !unconfirmed.is_empty() {
            message.push_str(&format!(
                " Interrupt delivery was not confirmed for {}. They may still be running.",
                crate::session::turn_execution::bounded_path_list(&unconfirmed)
            ));
        }
        message.push_str(&queued);
        (interrupted, Some(message), needs_retry)
    }
}

/// Unsettled targets in failed-turn order; an in-flight entry is owned by a Stop.
pub(crate) type FailedTurnStops = indexmap::IndexMap<String, FailedTurnStop>;

pub(crate) struct FailedTurnStop {
    in_flight: bool,
    followup_owner: Arc<FollowupTurn>,
    include_spawn_branch: bool,
}
