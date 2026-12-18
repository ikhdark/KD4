use super::*;
use crate::state::ElicitationReply;
use crate::turn_timing::InteractiveWaitKind;
use codex_protocol::mcp_approval_meta::APPROVAL_KIND_KEY as MCP_ELICITATION_APPROVAL_KIND_KEY;
use codex_protocol::mcp_approval_meta::APPROVAL_KIND_TOOL_SUGGESTION as MCP_ELICITATION_APPROVAL_KIND_TOOL_SUGGESTION;
use codex_protocol::mcp_approval_meta::TOOL_NAME_KEY as MCP_ELICITATION_TOOL_NAME_KEY;
use serde_json::Map;

const TOOL_SUGGESTION_ACTION_INSTALL: &str = "install";
const TOOL_SUGGESTION_ACTION_KEY: &str = "suggest_type";
const TOOL_SUGGESTION_TOOL_ID_KEY: &str = "tool_id";
const TOOL_SUGGESTION_TOOL_TYPE_KEY: &str = "tool_type";

#[derive(Debug, PartialEq, Eq)]
struct PluginInstallElicitationTelemetryMetadata {
    tool_type: String,
    tool_id: String,
    tool_name: String,
}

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
        if !token.starts_with("codex-turn-elicitation-") {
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
        _provider_request_id: RequestId,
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
                sent: false,
            };
        }

        // Provider and delegated request IDs can be reused in later turns.
        // The response route names this exact registration instead.
        let token = format!("codex-turn-elicitation-{}", uuid::Uuid::new_v4());
        let request_id = RequestId::String(token.clone().into());
        let (tx_response, rx_response) = oneshot::channel();
        let (owner, cleanup, originating_turn_state, prev_entry, _elicitation) = {
            let mut active = self.active_turn.lock().await;
            match active.as_mut().filter(|at| {
                // Terminal claim removes the task under this same lock. A
                // taskless startup reservation cannot own an interaction.
                at.task.as_ref().is_some_and(|task| {
                    task.turn_context.sub_id == turn_context.sub_id
                        && !task.cancellation_token.is_cancelled()
                }) && at
                    .terminal
                    .as_ref()
                    .is_some_and(|terminal| terminal.turn_id() == turn_context.sub_id)
            }) {
                Some(at) => {
                    let Some(task) = at.task.as_ref() else {
                        unreachable!("matched task");
                    };
                    let owner = task.cancellation_token.clone();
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
                }
                None => {
                    return McpServerElicitationOutcome {
                        response: None,
                        failure: None,
                        sent: false,
                    };
                }
            }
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
        let plugin_install_telemetry = plugin_install_elicitation_telemetry_metadata(&event);
        turn_context
            .turn_metadata_state
            .mark_user_input_requested_during_turn();
        tokio::select! {
            biased;
            () = owner.cancelled() => {
                return McpServerElicitationOutcome { response: None, failure: None, sent: false };
            }
            () = self.send_event(turn_context, event) => {}
        }
        if let Some(plugin_install_telemetry) = plugin_install_telemetry {
            turn_context
                .session_telemetry
                .record_plugin_install_elicitation_sent(
                    plugin_install_telemetry.tool_type.as_str(),
                    plugin_install_telemetry.tool_id.as_str(),
                    plugin_install_telemetry.tool_name.as_str(),
                );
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
        McpServerElicitationOutcome {
            response,
            failure,
            sent: true,
        }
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
                if value.starts_with("codex-turn-elicitation-"));
        let entry = {
            let mut active = self.active_turn.lock().await;
            match active.as_mut() {
                Some(at) if turn_owned && at.task.as_ref()
                    .is_some_and(|task| !task.cancellation_token.is_cancelled()) =>
                {
                    let mut ts = at.turn_state.lock().await;
                    ts.remove_pending_elicitation(&server_name, &id)
                }
                _ => None,
            }
        };
        if let Some(tx_response) = entry {
            tx_response
                .send(reply)
                .map_err(|e| anyhow::anyhow!("failed to send elicitation response: {e:?}"))?;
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

fn metadata_str<'a>(meta: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    meta.get(key).and_then(Value::as_str)
}

fn metadata_owned_string(meta: &Map<String, Value>, key: &str) -> Option<String> {
    metadata_str(meta, key)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn plugin_install_elicitation_telemetry_metadata(
    event: &EventMsg,
) -> Option<PluginInstallElicitationTelemetryMetadata> {
    let EventMsg::ElicitationRequest(ElicitationRequestEvent { request, .. }) = event else {
        return None;
    };
    let codex_protocol::approvals::ElicitationRequest::Form {
        meta: Some(Value::Object(meta)),
        ..
    } = request
    else {
        return None;
    };
    if metadata_str(meta, MCP_ELICITATION_APPROVAL_KIND_KEY)
        != Some(MCP_ELICITATION_APPROVAL_KIND_TOOL_SUGGESTION)
        || metadata_str(meta, TOOL_SUGGESTION_ACTION_KEY) != Some(TOOL_SUGGESTION_ACTION_INSTALL)
    {
        return None;
    }

    Some(PluginInstallElicitationTelemetryMetadata {
        tool_type: metadata_owned_string(meta, TOOL_SUGGESTION_TOOL_TYPE_KEY)?,
        tool_id: metadata_owned_string(meta, TOOL_SUGGESTION_TOOL_ID_KEY)?,
        tool_name: metadata_owned_string(meta, MCP_ELICITATION_TOOL_NAME_KEY)?,
    })
}
