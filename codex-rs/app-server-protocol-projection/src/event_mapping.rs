use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::convert_patch_changes;
use codex_app_server_protocol_types::is_valid_reasoning_part_index;
use codex_app_server_protocol_types::AgentMessageDeltaNotification;
use codex_app_server_protocol_types::CommandExecutionOutputDeltaNotification;
use codex_app_server_protocol_types::FileChangePatchUpdatedNotification;
use codex_app_server_protocol_types::ItemCompletedNotification;
use codex_app_server_protocol_types::ItemStartedNotification;
use codex_app_server_protocol_types::ReasoningSummaryPartAddedNotification;
use codex_app_server_protocol_types::ReasoningSummaryTextDeltaNotification;
use codex_app_server_protocol_types::ReasoningTextDeltaNotification;
use codex_app_server_protocol_types::TerminalInteractionNotification;
use codex_protocol::protocol::EventMsg;
use codex_app_server_protocol_types::ThreadItem;
use codex_protocol::ThreadId;
use codex_protocol::items::TurnItem;
use codex_protocol::user_input::InputReceiptKind;
use codex_protocol::user_input::USER_INPUT_ITEM_ID_BASE;
use codex_protocol::user_input::input_receipt_suffix;

/// Use the original event owner even when projecting history copied into a fork.
pub(crate) fn turn_start_marker(thread_id: ThreadId, source: &TurnItem) -> Option<bool> {
    let TurnItem::UserMessage(user) = source else {
        return None;
    };
    let client = user.client_id.as_deref()?;
    let suffix = user.id.strip_prefix(USER_INPUT_ITEM_ID_BASE)?.strip_prefix('_')?;
    if suffix.len() != 64 || !suffix.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let start = input_receipt_suffix(thread_id, InputReceiptKind::Start.as_str(), "", client).ok()?;
    Some(start == suffix)
}

pub(crate) fn project_event_item(thread_id: ThreadId, item: TurnItem) -> ThreadItem {
    let marker = turn_start_marker(thread_id, &item);
    let mut projected = ThreadItem::from(item);
    if let ThreadItem::UserMessage { is_turn_start, .. } = &mut projected {
        *is_turn_start = marker;
    }
    projected
}

/// Project a live or active-replay item event, skipping reasoning data whose part
/// index cannot be represented by the v2 wire contract.
pub fn stream_item_event_to_server_notification(
    msg: EventMsg,
    thread_id: &str,
    turn_id: &str,
) -> Option<ServerNotification> {
    let part_index = match &msg {
        EventMsg::ReasoningContentDelta(event) => Some(event.summary_index),
        EventMsg::ReasoningRawContentDelta(event) => Some(event.content_index),
        EventMsg::AgentReasoningSectionBreak(event) => Some(event.summary_index),
        _ => None,
    };
    if part_index.is_some_and(|index| !is_valid_reasoning_part_index(index)) {
        return None;
    }
    Some(item_event_to_server_notification(msg, thread_id, turn_id))
}

/// Build the v2 app-server notification that directly corresponds to a single core event.
///
/// This only covers the stateless event-to-notification projections that have a one-to-one
/// mapping. Callers remain responsible for any surrounding state checks or side effects before
/// invoking this helper.
pub fn item_event_to_server_notification(
    msg: EventMsg,
    thread_id: &str,
    turn_id: &str,
) -> ServerNotification {
    let thread_id = thread_id.to_string();
    // Late canonical lifecycle events retain their explicit owner. Progress
    // without a lifecycle owner remains scoped by its caller.
    let owner = match &msg {
        EventMsg::ItemStarted(event) => Some(event.turn_id.as_str()),
        EventMsg::ItemCompleted(event) => Some(event.turn_id.as_str()),
        _ => None,
    };
    let turn_id = owner
        .filter(|id| !id.is_empty())
        .unwrap_or(turn_id)
        .to_string();
    match msg {
        EventMsg::AgentMessageContentDelta(event) => {
            let codex_protocol::protocol::AgentMessageContentDeltaEvent { item_id, delta, .. } =
                event;
            ServerNotification::AgentMessageDelta(AgentMessageDeltaNotification {
                thread_id,
                turn_id,
                item_id,
                delta,
                source_occurrence: None,
                replayed: false,
            })
        }
        EventMsg::ReasoningContentDelta(event) => {
            ServerNotification::ReasoningSummaryTextDelta(ReasoningSummaryTextDeltaNotification {
                thread_id,
                turn_id,
                item_id: event.item_id,
                delta: event.delta,
                summary_index: event.summary_index,
            })
        }
        EventMsg::ReasoningRawContentDelta(event) => {
            ServerNotification::ReasoningTextDelta(ReasoningTextDeltaNotification {
                thread_id,
                turn_id,
                item_id: event.item_id,
                delta: event.delta,
                content_index: event.content_index,
            })
        }
        EventMsg::AgentReasoningSectionBreak(event) => {
            ServerNotification::ReasoningSummaryPartAdded(ReasoningSummaryPartAddedNotification {
                thread_id,
                turn_id,
                item_id: event.item_id,
                summary_index: event.summary_index,
            })
        }
        EventMsg::ItemStarted(item_started_event) => {
            ServerNotification::ItemStarted(ItemStartedNotification {
                thread_id,
                turn_id,
                item: project_event_item(item_started_event.thread_id, item_started_event.item),
                started_at_ms: item_started_event.started_at_ms,
            })
        }
        EventMsg::ItemCompleted(item_completed_event) => {
            ServerNotification::ItemCompleted(ItemCompletedNotification {
                thread_id,
                turn_id,
                item: project_event_item(item_completed_event.thread_id, item_completed_event.item),
                completed_at_ms: item_completed_event.completed_at_ms,
            })
        }
        EventMsg::PatchApplyUpdated(event) => {
            ServerNotification::FileChangePatchUpdated(FileChangePatchUpdatedNotification {
                thread_id,
                turn_id,
                item_id: event.call_id,
                changes: convert_patch_changes(&event.changes),
            })
        }
        EventMsg::ExecCommandOutputDelta(exec_command_output_delta_event) => {
            let item_id = exec_command_output_delta_event.call_id;
            let (delta, decoding_lossy) =
                match String::from_utf8(exec_command_output_delta_event.chunk) {
                    Ok(delta) => (delta, false),
                    Err(error) => (String::from_utf8_lossy(error.as_bytes()).into_owned(), true),
                };
            ServerNotification::CommandExecutionOutputDelta(
                CommandExecutionOutputDeltaNotification {
                    thread_id,
                    turn_id,
                    item_id,
                    delta,
                    stream: exec_command_output_delta_event.stream,
                    decoding_lossy,
                    display: None,
                },
            )
        }
        EventMsg::TerminalInteraction(terminal_event) => {
            ServerNotification::TerminalInteraction(TerminalInteractionNotification {
                thread_id,
                turn_id,
                item_id: terminal_event.call_id,
                process_id: terminal_event.process_id,
                stdin: terminal_event.stdin,
            })
        }
        _ => unreachable!("unsupported item event"),
    }
}
