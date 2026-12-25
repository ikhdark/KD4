//! Owns ending a turn that only opened a remote project.

use std::sync::Arc;

use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::turn::input::record_inspected_inputs;
use crate::session::turn_context::TurnContext;
use crate::output_item_completion::TurnItemContributorPolicy;
use crate::output_item_completion::handle_non_tool_response_item;
use crate::tasks::TurnTaskResult;

pub(in crate::session) struct OpenedRemoteProject;

pub(in crate::session::turn) async fn finish_opened_remote_project(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    input: &[TurnInput],
) -> CodexResult<TurnTaskResult> {
    record_inspected_inputs(sess, turn_context, input).await?;
    let text = format!(
        "Opened {}. Continue here. The phone's Projects list groups recent chats by folder, so older folders can drop off. To reopen one, send /project followed by its path in a new chat.",
        turn_context.cwd().display()
    );
    let message = ResponseItem::Message {
        id: None,
        role: "assistant".into(),
        content: vec![ContentItem::OutputText { text: text.clone() }],
        phase: Some(codex_protocol::models::MessagePhase::FinalAnswer),
        internal_chat_message_metadata_passthrough: None,
    };
    let item = handle_non_tool_response_item(
        sess,
        TurnItemContributorPolicy::Run(turn_context.extension_data.as_ref()),
        &message,
    )
    .await
    .ok_or_else(|| CodexErr::Fatal("Could not display the opened project".into()))?;
    sess.record_conversation_items(turn_context, &[message]).await?;
    crate::output_item_completion::emit_synthetic_item_start(sess, turn_context, &item).await;
    sess.emit_turn_item_completed(turn_context, item).await;
    Ok(TurnTaskResult {
        last_agent_message: Some(text),
        defer_pending_input: true,
        ..TurnTaskResult::default()
    })
}
