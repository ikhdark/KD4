use std::sync::Arc;
use std::sync::Weak;

use codex_protocol::items::TurnItem;
use codex_tools::ConversationHistory;
use codex_tools::ConversationHistoryRequirement;
use codex_tools::ExtensionItem;
use codex_tools::ToolCall as ExtensionToolCall;
use codex_tools::ToolEnvironment;
use codex_tools::ToolName;
use codex_tools::ToolSearchInfo;
use codex_tools::ToolSpec;
use codex_tools::TurnItemEmissionFuture;
use codex_tools::TurnItemEmitter;

use codex_protocol::models::SandboxPermissions;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::apply_granted_turn_permissions_uri;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

pub(crate) struct ExtensionToolAdapter(
    Arc<dyn codex_tools::ToolExecutor<ExtensionToolCall>>,
    ToolSpec,
);

impl ExtensionToolAdapter {

    pub(crate) fn with_registered_spec(
        executor: Arc<dyn codex_tools::ToolExecutor<ExtensionToolCall>>,
        spec: ToolSpec,
    ) -> Self {
        // Registration and payload dispatch must use the same validated contract,
        // even when a contributor can produce a different spec on its next call.
        Self(executor, spec)
    }
}

impl ToolExecutor<ToolInvocation> for ExtensionToolAdapter {
    fn tool_name(&self) -> ToolName {
        // Scheduling and hooks must use the same identity that passed registration.
        self.1
            .sole_callable_tool_name()
            .unwrap_or_else(|| unreachable!("extension tool spec was validated at registration"))
    }

    fn spec(&self) -> ToolSpec {
        self.1.clone()
    }

    fn exposure(&self) -> crate::tools::registry::ToolExposure {
        self.0.exposure()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        self.0.supports_parallel_tool_calls()
    }

    fn search_info_for_registered_spec(
        &self,
        registered_spec: &ToolSpec,
    ) -> Option<ToolSearchInfo> {
        let search_info = self.0.search_info()?;
        ToolSearchInfo::from_spec(
            search_info.entry.search_text,
            registered_spec,
            search_info.source_info,
        )
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        let history_requirement = self.0.conversation_history_requirement(&invocation.payload);
        Box::pin(async move {
            let call = tokio::select! {
                _ = invocation.cancellation_token.cancelled() => {
                    return Err(crate::FunctionCallError::RespondToModel(
                        "extension tool call cancelled".to_string(),
                    ));
                }
                call = to_extension_call(&invocation, history_requirement) => call,
            };
            self.0.handle(call).await
        })
    }
}




impl CoreToolRuntime for ExtensionToolAdapter {
    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        match &self.1 {
            ToolSpec::Freeform(_) => matches!(payload, ToolPayload::Custom { .. }),
            _ => matches!(payload, ToolPayload::Function { .. }),
        }
    }

    fn waits_for_runtime_cancellation(&self) -> bool {
        self.0.handles_runtime_cancellation()
    }
}

struct CoreTurnItemEmitter {
    session: Weak<Session>,
    turn: Weak<TurnContext>,
}

impl CoreTurnItemEmitter {
    fn target(&self) -> Option<(Arc<Session>, Arc<TurnContext>)> {
        self.session.upgrade().zip(self.turn.upgrade())
    }
}

impl TurnItemEmitter for CoreTurnItemEmitter {
    fn emit_started<'a>(&'a self, item: ExtensionItem) -> TurnItemEmissionFuture<'a> {
        Box::pin(async move {
            if let Some((session, turn)) = self.target() {
                let item = TurnItem::Extension(item);
                session.emit_turn_item_started(turn.as_ref(), &item).await;
            }
        })
    }

    fn emit_completed<'a>(&'a self, item: ExtensionItem) -> TurnItemEmissionFuture<'a> {
        Box::pin(async move {
            if let Some((session, turn)) = self.target() {
                let item = TurnItem::Extension(item);
                session.emit_turn_item_completed(turn.as_ref(), item).await;
            }
        })
    }
}

async fn to_extension_call(
    invocation: &ToolInvocation,
    history_requirement: ConversationHistoryRequirement,
) -> ExtensionToolCall {
    let conversation_history = match history_requirement {
        ConversationHistoryRequirement::Full => ConversationHistory::from_shared_items(
            invocation
                .session
                .clone_history()
                .await
                .into_shared_raw_items(),
        ),
        ConversationHistoryRequirement::None => ConversationHistory::default(),
    };
    let snapshot = &invocation.step_context.environments;
    let local_environment = if let Some(environment) = snapshot.primary() {
        let additional_permissions = apply_granted_turn_permissions_uri(
            invocation.session.as_ref(),
            environment.environment.approval_scope_id(),
            environment.cwd(),
            SandboxPermissions::UseDefault,
            /*additional_permissions*/ None,
        )
        .await
        .additional_permissions_uri;
        let file_system_sandbox_context = codex_file_system::FileSystemSandboxContext {
            permissions: codex_sandboxing::policy_transforms::effective_permission_profile_uri(
                &invocation.step_context.turn.permission_profile(),
                additional_permissions.as_ref(),
            ),
            ..Default::default()
        };
        ToolEnvironment::Ready {
            cwd: environment.cwd().clone(),
            file_system: environment.environment.get_filesystem(),
            file_system_sandbox_context: Box::new(file_system_sandbox_context),
        }
    } else {
        match snapshot.starting() {
            Some(starting) if starting.has_failed() => ToolEnvironment::Failed,
            Some(_) => ToolEnvironment::Starting,
            None => ToolEnvironment::Unavailable,
        }
    };
    ExtensionToolCall {
        turn_id: invocation.step_context.turn.sub_id.clone(),
        call_id: invocation.call_id.clone(),
        tool_name: invocation.tool_name.clone(),
        model: invocation.step_context.turn.model_info.slug.clone(),
        truncation_policy: invocation
            .step_context
            .turn
            .model_info
            .truncation_policy
            .into(),
        source: extension_tool_call_source(invocation.source.clone()),
        conversation_history,
        turn_item_emitter: Arc::new(CoreTurnItemEmitter {
            session: Arc::downgrade(&invocation.session),
            turn: Arc::downgrade(&invocation.step_context.turn),
        }),
        cancellation_token: invocation.cancellation_token.clone(),
        local_environment,
        payload: invocation.payload.clone(),
    }
}

fn extension_tool_call_source(source: ToolCallSource) -> codex_tools::ToolCallSource {
    match source {
        ToolCallSource::Direct => codex_tools::ToolCallSource::Direct,
        ToolCallSource::CodeMode {
            cell_id,
            parent_call_id,
            runtime_tool_call_id,
            nested_deadline,
            ..
        } => codex_tools::ToolCallSource::CodeMode {
            cell_id,
            parent_call_id,
            runtime_tool_call_id,
            nested_deadline,
        },
    }
}
