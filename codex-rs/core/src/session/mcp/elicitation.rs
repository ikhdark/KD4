use super::*;
use crate::session::approvals::interactive_approval_owner;
use crate::state::ElicitationReply;
use crate::turn_timing::InteractiveWaitKind;

const TURN_ELICITATION_PREFIX: &str = "codex-turn-elicitation-";

impl Session {
    pub(crate) fn mcp_elicitation_lifecycle(&self) -> codex_mcp::ElicitationLifecycle {
        let elicitations = self.services.elicitations.clone();
        codex_mcp::ElicitationLifecycle::new(move || elicitations.register())
    }

    pub(crate) fn turn_mcp_elicitation_lifetime(
        &self,
        request_id: &codex_protocol::mcp::RequestId,
    ) -> Option<tokio_util::sync::CancellationToken> {
        let codex_protocol::mcp::RequestId::String(token) = request_id else {
            return None;
        };
        if !token.starts_with(TURN_ELICITATION_PREFIX) {
            return None;
        }
        let lifetimes = self.turn_mcp_elicitation_lifetimes.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some(lifetimes.get(token).cloned().unwrap_or_else(|| {
            // A retired turn-owned event may still be in the delivery queue.
            let retired = tokio_util::sync::CancellationToken::new();
            retired.cancel();
            retired
        }))
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    pub async fn request_mcp_server_elicitation(
        &self,
        turn_context: &TurnContext,
        server_name: String,
        request: ElicitationRequest,
    ) -> McpServerElicitationOutcome {
        if self
            .services
            .latest_mcp_runtime()
            .manager()
            .elicitations_auto_deny()
        {
            return McpServerElicitationOutcome {
                response: Some(ElicitationResponse {
                    action: codex_rmcp_client::ElicitationAction::Decline,
                    content: None,
                    meta: None,
                }),
                failure: None,
            };
        }

        // Provider and delegated request IDs can be reused in later turns.
        // The response route names this exact registration instead.
        let token = format!("{TURN_ELICITATION_PREFIX}{}", uuid::Uuid::new_v4());
        let request_id = RequestId::String(token.clone().into());
        let (tx_response, rx_response) = oneshot::channel();
        let (owner, cleanup, originating_turn_state, prev_entry, _elicitation) = {
            let active = self.active_turn.lock().await;
            let (Some(at), Some(owner)) = (
                active.as_ref(),
                interactive_approval_owner(active.as_ref(), &turn_context.sub_id),
            ) else {
                return McpServerElicitationOutcome {
                    response: None,
                    failure: None,
                };
            };
            let mut ts = at.turn_state.lock().await;
            let cleanup = owner.child_token();
            self.turn_mcp_elicitation_lifetimes.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(token.clone(), cleanup.clone());
            let previous = ts.insert_pending_elicitation(
                server_name.clone(),
                request_id.clone(),
                tx_response,
            );
            (
                owner,
                cleanup,
                Arc::clone(&at.turn_state),
                previous,
                self.services.elicitations.register(),
            )
        };
        let _cleanup_on_drop = cleanup.clone().drop_guard();
        {
            let turn_state = originating_turn_state;
            let server_name = server_name.clone();
            let request_id = request_id.clone();
            let token = token.clone();
            let session = self.self_weak.clone();
            self.terminal_tasks.spawn(async move {
                cleanup.cancelled().await;
                if let Some(session) = session.upgrade() {
                    session.turn_mcp_elicitation_lifetimes.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&token);
                }
                let sender = turn_state.lock().await.remove_pending_elicitation(&server_name, &request_id);
                drop(sender);
            });
        }
        if prev_entry.is_some() {
            warn!(target: "codex_core::session::mcp",
                "Overwriting existing pending elicitation for server_name: {server_name}, request_id: {request_id}"
            );
        }
        drop(prev_entry);
        let id = codex_protocol::mcp::RequestId::String(token);
        let event = EventMsg::ElicitationRequest(ElicitationRequestEvent {
            turn_id: Some(turn_context.sub_id.clone()),
            server_name,
            id,
            request,
        });
        turn_context
            .turn_metadata_state
            .mark_user_input_requested_during_turn();
        tokio::select! {
            biased;
            () = owner.cancelled() => {
                return McpServerElicitationOutcome { response: None, failure: None };
            }
            () = self.send_event(turn_context, event) => {}
        }
        let _interactive_wait_guard = turn_context
            .turn_timing_state
            .begin_interactive_wait(InteractiveWaitKind::McpElicitation);
        let (response, failure) = tokio::select! {
            biased;
            () = owner.cancelled() => (None, None),
            reply = rx_response => match reply {
                Ok(Ok(response)) => (Some(response), None),
                Ok(Err(failure)) => (None, Some(failure)),
                Err(_) => (None, Some(ElicitationReplyFailure::MissingResponse)),
            },
        };
        McpServerElicitationOutcome { response, failure }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and manager fallback must stay serialized"
    )]
    pub async fn resolve_elicitation(
        &self,
        server_name: String,
        id: RequestId,
        reply: ElicitationReply,
    ) -> anyhow::Result<()> {
        let turn_owned = matches!(&id,
            rmcp::model::NumberOrString::String(value)
                if value.starts_with(TURN_ELICITATION_PREFIX));
        let entry = {
            let active = self.active_turn.lock().await;
            if turn_owned && let Some(at) = active.as_ref() {
                let mut ts = at.turn_state.lock().await;
                // Settle only this exact waiter. If interrupted, dropping its
                // sender releases the request without forwarding a decision.
                ts.remove_pending_elicitation(&server_name, &id).filter(|_| {
                    at.terminal.as_ref().is_some_and(|terminal| {
                        interactive_approval_owner(Some(at), terminal.turn_id()).is_some()
                    })
                })
            } else {
                None
            }
        };
        if let Some(tx_response) = entry {
            tx_response
                .send(reply)
                .map_err(codex_mcp::elicitation_response_undelivered)?;
            return Ok(());
        }

        if turn_owned {
            anyhow::bail!("elicitation request is no longer active");
        }
        self.services
            .latest_mcp_runtime()
            .manager_arc()
            .resolve_elicitation(
                server_name,
                id,
                reply.unwrap_or_else(|_| ElicitationResponse {
                    action: codex_rmcp_client::ElicitationAction::Decline,
                    content: None,
                    meta: None,
                }),
            )
            .await
    }
}
