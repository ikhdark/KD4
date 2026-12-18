//! Track and interrupt only agent branches owned by a failed or interrupted turn.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;

use crate::agent::control::FollowupTurn;
use crate::session::turn_context::TurnContext;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;

use super::FailedTurnStop;
use super::FailedTurnStops;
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

/// Bounded, caller-owned fanout. All attempts share the original deadline,
/// including children waiting for a fanout slot. Identity order is stable.
async fn collect_failed_turn_interrupts<F: Future<Output = &'static str>>(
    mut children: Vec<codex_protocol::ThreadId>,
    deadline: tokio::time::Instant,
    interrupt: impl Fn(codex_protocol::ThreadId) -> F,
) -> Vec<(codex_protocol::ThreadId, &'static str)> {
    children.sort_unstable_by_key(ToString::to_string);
    children.dedup();
    let mut outcomes = futures::stream::iter(children.into_iter().map(|id| {
        let interrupt = &interrupt;
        async move {
            let outcome = if tokio::time::Instant::now() >= deadline {
                "not_attempted_before_deadline"
            } else {
                tokio::time::timeout_at(deadline, interrupt(id))
                    .await
                    .unwrap_or("timed_out")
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

impl Session {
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

    /// An ordinary failure of this turn says nothing about the agents it
    /// started, so they finish the work they already have. The failed turn is
    /// not restarted, their completions do not wake it and they cannot
    /// delegate, so no new agent work or inference starts here. Each result is
    /// sealed under its task assignment and queued for this thread's next
    /// message; the queue is in memory, so after a restart the sealed receipt
    /// is the copy a turn reads. The turn is remembered so a stop request can
    /// still reach them.
    pub(super) async fn leave_spawned_agents_running_after_failed_turn(&self, turn_context: &TurnContext) {
        let control = &self.services.agent_control;
        let label = |thread_id: codex_protocol::ThreadId| {
            control
                .get_agent_metadata(thread_id)
                .and_then(|metadata| metadata.agent_path)
                .map_or_else(|| thread_id.to_string(), |path| path.as_str().to_string())
        };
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
                    collect_failed_turn_interrupts(children, deadline, |id| async move {
                        if matches!(
                            control.get_status(id).await,
                            crate::agent::AgentStatus::PendingInit
                                | crate::agent::AgentStatus::Running
                        ) {
                            "running"
                        } else {
                            "not_running"
                        }
                    })
                    .await
                {
                    match outcome {
                        "running" => running.push(label(thread_id)),
                        "not_running" => {}
                        _ => unlisted = true,
                    }
                }
            }
            _ => unlisted = true,
        }
        let mut queued = Vec::new();
        for author in self.input_queue.pending_mailbox_authors().await {
            let author = author.as_str().to_string();
            if !queued.contains(&author) {
                queued.push(author);
            }
        }
        let followup_work = turn_context.followup_owner().has_work();
        if !running.is_empty() || unlisted || followup_work {
            self.remember_failed_turn_stop_target(turn_context);
        }
        if running.is_empty() && queued.is_empty() && !unlisted && !followup_work {
            return;
        }
        let mut message =
            "This turn ended on an error, so it will not read results from agents.".to_string();
        if !running.is_empty() {
            message.push_str(&format!(
                " Agents it started or reused keep running until their current work is done: {}. The failure does not request new agent work. Each result is stored with its task assignment and delivered with your next message; after a restart it is not delivered again, so read it with agent_task/get or agent_team/list. A stop request for this thread stops them.",
                crate::session::turn_execution::bounded_path_list(&running)
            ));
        }
        if unlisted {
            message.push_str(
                " Not every agent could be listed in time; any still running were left running, and a stop request for this thread stops them.",
            );
        }
        if followup_work {
            message.push_str(
                " Previously requested follow-ups may still run. A stop request for this turn revokes their pending wakes and targets only their associated running turns.",
            );
        }
        if !queued.is_empty() {
            message.push_str(&format!(
                " Results queued from {} will be delivered with your next message.",
                crate::session::turn_execution::bounded_path_list(&queued)
            ));
        }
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
                    "This turn ended on an error, so it will not read results from agents."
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
        let label = |thread_id: codex_protocol::ThreadId| {
            control
                .get_agent_metadata(thread_id)
                .and_then(|metadata| metadata.agent_path)
                .map_or_else(|| thread_id.to_string(), |path| path.as_str().to_string())
        };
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
        let exact_delivery = collect_failed_turn_interrupts(
            exact.keys().copied().collect(),
            deadline,
            |id| {
                let targets = &exact[&id];
                async move {
                    let mut failed = false;
                    for (child_turn, wake) in targets {
                        match control.interrupt_followup_turn(id, child_turn, wake).await {
                            Ok(true) => return "enqueued",
                            Ok(false) => {}
                            Err(_) => failed = true,
                        }
                    }
                    if failed { "failed" } else { "not_running" }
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
            Ok(collect_failed_turn_interrupts(children, deadline, |id| {
                let root = subtree[&id];
                async move {
                    if !matches!(
                        control.get_status(id).await,
                        crate::agent::AgentStatus::PendingInit | crate::agent::AgentStatus::Running
                    ) {
                        return "not_running";
                    }
                    match control.interrupt_spawn_owned_agent(id, root).await {
                        Ok(true) => "enqueued",
                        Ok(false) => "not_running",
                        Err(_) => "failed",
                    }
                }
            }).await)
        };
        let (exact_outcomes, spawn_outcomes) = tokio::join!(exact_delivery, spawn_delivery);
        let spawn_outcomes = spawn_outcomes.unwrap_or_else(|failure| {
            unconfirmed.push(failure.to_string());
            Vec::new()
        });
        for (thread_id, outcome) in exact_outcomes.into_iter().chain(spawn_outcomes) {
            match outcome {
                "enqueued" => interrupted.push(label(thread_id)),
                "not_running" => {}
                _ => unconfirmed.push(format!("{} ({outcome})", label(thread_id))),
            }
        }
        let mut queued = Vec::new();
        for author in self.input_queue.pending_mailbox_authors().await {
            let author = author.as_str().to_string();
            if !queued.contains(&author) {
                queued.push(author);
            }
        }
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
        if !queued.is_empty() {
            message.push_str(&format!(
                " Results queued from {} will be delivered with your next message.",
                crate::session::turn_execution::bounded_path_list(&queued)
            ));
        }
        (interrupted, Some(message), needs_retry)
    }
}
