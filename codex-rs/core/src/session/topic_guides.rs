//! Delivers the guide of a topic once per context, when one of its tools is first called or found.

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::PoisonError;

use codex_context_fragments::RenderedContextFragment;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_tools::ToolName;

use crate::context::ContextualUserFragment;
use crate::context::desktop_instructions;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

/// The root's assignments, messages and waits. Status reads and stops need no guide.
const TEAM_TOOLS: [&str; 4] = ["spawn_agent", "send_message", "followup_task", "wait_agent"];
const IMAGE_NAMESPACE: &str = "image_gen";
const IMAGE_TOOL: &str = "imagegen";

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Topic {
    Team,
    Images,
    /// How to run a changed turn of KD4 itself.
    OfflineTurn,
    /// The Desktop sections that name this tool.
    Desktop(String),
}

/// Topics whose guide the next request carries, unless its context has it already.
#[derive(Default)]
struct Due(Mutex<BTreeSet<Topic>>);

/// Takes a note for a tool that was called, or that a search returned.
pub(crate) fn note_tool(turn: &TurnContext, tool: &ToolName) {
    let name = tool.name.as_str();
    // A tool of somebody else's server can have the same name as one of KD4.
    let topic = match tool.namespace.as_deref() {
        None if TEAM_TOOLS.contains(&name) && !turn.session_source.is_non_root_agent() => Topic::Team,
        Some(IMAGE_NAMESPACE) if name == IMAGE_TOOL => Topic::Images,
        _ if desktop_instructions::has_guidance_for(name) => Topic::Desktop(name.to_owned()),
        _ => return,
    };
    note(turn, topic);
}

/// The routes to run changed KD4 code name the offline turn.
pub(crate) fn note_offline_turn(turn: &TurnContext) {
    note(turn, Topic::OfflineTurn);
}

fn note(turn: &TurnContext, topic: Topic) {
    let due = turn.extension_data.get_or_init(Due::default);
    due.0.lock().unwrap_or_else(PoisonError::into_inner).insert(topic);
}

/// History is the record of what this context was given: a compaction that drops a guide lets
/// the next call bring it back. Without a noted tool this reads nothing.
pub(crate) async fn record_due(sess: &Session, turn: &TurnContext) -> CodexResult<()> {
    let Some(due) = turn.extension_data.get::<Due>() else {
        return Ok(());
    };
    let topics = std::mem::take(&mut *due.0.lock().unwrap_or_else(PoisonError::into_inner));
    let mut guides = Vec::new();
    for topic in topics {
        match topic {
            Topic::Team => guides.push(super::multi_agents::full_usage_hint_text(turn, &turn.session_source)),
            Topic::Images => match crate::tools::handlers::read_file::image_workflow(turn).await {
                Ok(text) => guides.push(text),
                // The locator named in the hint reports the same error when it is read.
                Err(error) => tracing::warn!(%error, "image workflow not delivered"),
            },
            Topic::OfflineTurn => guides.push(codex_code_mode::OFFLINE_TURN.to_owned()),
            Topic::Desktop(tool) => guides.extend(
                turn.developer_instructions.as_deref().into_iter()
                    .flat_map(|instructions| desktop_instructions::guidance_for(instructions, &tool)),
            ),
        }
    }
    if guides.is_empty() {
        return Ok(());
    }
    let mut wanted = Vec::<String>::new();
    for guide in guides.into_iter().map(|text| format!("<guide>\n{text}\n</guide>")) {
        // Two Desktop tools can name the same section.
        if !wanted.contains(&guide) {
            wanted.push(guide);
        }
    }
    let history = sess.clone_history().await;
    wanted.retain(|guide| !history.raw_items().iter().any(|item| is_developer_text(item, guide)));
    drop(history);
    if wanted.is_empty() {
        return Ok(());
    }
    let items = wanted.into_iter()
        .map(|guide| ContextualUserFragment::into(RenderedContextFragment::new("developer", guide)))
        .collect::<Vec<_>>();
    sess.record_conversation_items(turn, &items).await?;
    Ok(())
}

fn is_developer_text(item: &ResponseItem, wanted: &str) -> bool {
    matches!(item, ResponseItem::Message { role, content, .. } if role == "developer"
        && content.iter().any(|part| matches!(part, ContentItem::InputText { text } if text == wanted)))
}