//! Owns which processes of the loaded recording a resumed or forked session cannot control, and
//! the notice that says so.

use super::*;

const UNIFIED_EXEC_RESUME_INVALIDATION_START: &str = "<unified_exec_resume_invalidated>";
const UNIFIED_EXEC_RESUME_INVALIDATION_END: &str = "</unified_exec_resume_invalidated>";
const PROCESSES_NOT_CARRIED_OVER: &str = concat!(
    "Processes and cells from before this resume or fork cannot be controlled here; do not poll their session IDs. ",
    "Whether they finished is not established beyond their results: they may have taken effect, so check before repeating one. ",
    "Read a saved result with manage_process/interact (session_id, incarnation), saved output by raw_output_artifact_id. ",
    "Newly returned session IDs are valid. Recorded handles:",
);

/// Reserve handles from the entire reloaded rollout, including compacted and
/// rolled-back spans. Those handles may still be present in retained receipts.
fn recorded_native_command_process(
    item: &RolloutItem,
) -> Option<(u32, &codex_protocol::items::CommandExecutionItem)> {
    let item = match item {
        RolloutItem::EventMsg(EventMsg::ItemStarted(event)) => &event.item,
        RolloutItem::EventMsg(EventMsg::ItemCompleted(event)) => &event.item,
        _ => return None,
    };
    let codex_protocol::items::TurnItem::CommandExecution(command) = item else {
        return None;
    };
    Some((command.process_id.as_deref()?.parse().ok()?, command))
}

pub(in crate::session) fn historical_process_ids(items: &[RolloutItem]) -> HashSet<u32> {
    fn text_ids(text: &str, ids: &mut HashSet<u32>) {
        for prefix in [
            crate::tools::code_mode::RUNNING_COMMAND_SESSION_ID,
            "\"session_id\"",
            "\"polled_session_id\"",
            "\"process_id\"",
        ] {
            for (offset, _) in text.match_indices(prefix) {
                let mut suffix = text[offset + prefix.len()..].trim_start();
                if prefix.ends_with('"') {
                    let Some(value) = suffix.strip_prefix(':') else {
                        continue;
                    };
                    suffix = value.trim_start().trim_start_matches('"');
                }
                let digits = suffix.bytes().take_while(u8::is_ascii_digit).count();
                if let Ok(id) = suffix[..digits].parse() {
                    ids.insert(id);
                }
            }
        }
    }
    fn response_ids(item: &ResponseItem, ids: &mut HashSet<u32>) {
        if let Some(inventory) = crate::unified_exec::process_inventory::recorded_inventory(item) {
            for entry in inventory["entries"].as_array().into_iter().flatten() {
                if let Some(id) = entry["session_id"]
                    .as_u64()
                    .and_then(|id| u32::try_from(id).ok())
                {
                    ids.insert(id);
                }
            }
        }
        match item {
            ResponseItem::FunctionCallOutput { output, .. }
            | ResponseItem::CustomToolCallOutput { output, .. } => {
                if let Some(text) = output.body.to_text() {
                    text_ids(&text, ids);
                }
            }
            ResponseItem::FunctionCall { arguments, .. } => text_ids(arguments, ids),
            ResponseItem::CustomToolCall { input, .. } => text_ids(input, ids),
            _ => {}
        }
    }
    let mut ids = HashSet::new();
    for item in items {
        if let Some((id, _)) = recorded_native_command_process(item) {
            ids.insert(id);
            continue;
        }
        let id = match item {
            RolloutItem::EventMsg(EventMsg::TerminalInteraction(event)) => {
                Some(event.process_id.as_str())
            }
            RolloutItem::ResponseItem(item) => {
                response_ids(item, &mut ids);
                None
            }
            RolloutItem::Compacted(item) => {
                for item in &item.replacement_history {
                    response_ids(item, &mut ids);
                }
                None
            }
            _ => None,
        };
        if let Some(id) = id.and_then(|id| id.parse().ok()) {
            ids.insert(id);
        }
    }
    ids
}

pub(crate) fn is_unified_exec_resume_invalidation(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { role, content, .. }
        if role == "developer" && matches!(content.as_slice(),
            [ContentItem::InputText { text }]
                if text.starts_with(UNIFIED_EXEC_RESUME_INVALIDATION_START)))
}

/// The notice that covers every process and cell from before this resume or
/// fork: the last recorded one while nothing newer needs one, else a new one to
/// append. Earlier notices and inventories stay: the provider holds them, and
/// removing one would bill everything after it again.
pub(in crate::session) fn unified_exec_resume_invalidation(
    history: &[ResponseItem],
    rollout: &[RolloutItem],
) -> Option<ResponseItem> {
    let recorded = history.iter().rposition(is_unified_exec_resume_invalidation);
    let unified_exec_call_ids = history
        .iter()
        .filter_map(|item| match item {
            ResponseItem::FunctionCall {
                name,
                namespace: None,
                call_id,
                ..
            } if matches!(name.as_str(), "exec_command" | "write_stdin") => Some(call_id.as_str()),
            _ => None,
        })
        .collect::<HashSet<_>>();
    let code_mode_call_ids = history
        .iter()
        .filter_map(|item| match item {
            ResponseItem::CustomToolCall {
                name,
                namespace: None,
                call_id,
                ..
            } if name == "exec" => Some(call_id.as_str()),
            ResponseItem::FunctionCall {
                name,
                namespace: None,
                call_id,
                ..
            } if matches!(name.as_str(), "exec" | "wait") => Some(call_id.as_str()),
            _ => None,
        })
        .collect::<HashSet<_>>();
    let mut handles = ResumeHandles::new();
    // Inventory is an observation of the previous owner, never live authority
    // in this owner. Preserve its identities in the existing invalidation notice.
    let record_inventory = |handles: &mut ResumeHandles, item: &ResponseItem, observed_at| {
        if let Some(inventory) = crate::unified_exec::process_inventory::recorded_inventory(item) {
            for entry in inventory["entries"].as_array().into_iter().flatten() {
                if let Some(id) = entry["session_id"]
                    .as_u64()
                    .and_then(|id| u32::try_from(id).ok())
                {
                    let artifact = entry["raw_output_artifact_id"]
                        .as_str()
                        .filter(|id| id.len() <= 160)
                        .map(str::to_string);
                    record_resume_handle(
                        handles, id, entry["incarnation"].as_str(), artifact, observed_at,
                    );
                }
            }
        }
    };
    for (position, item) in history.iter().enumerate() {
        record_inventory(&mut handles, item, (false, position));
    }
    // Canonical lifecycle items are host-produced and persisted independently
    // of script text. Never infer nested handles/artifacts from printed JSON.
    for (position, item) in rollout.iter().enumerate() {
        // A later checkpoint can replace a prior inventory with the resume
        // notice. The durable wait owner still sees those original entries.
        match item {
            RolloutItem::ResponseItem(item) => record_inventory(&mut handles, item, (true, position)),
            RolloutItem::Compacted(checkpoint) => {
                for item in &checkpoint.replacement_history {
                    record_inventory(&mut handles, item, (true, position));
                }
            }
            _ => {}
        }
        let Some((id, command)) = recorded_native_command_process(item)
        else {
            continue;
        };
        let artifact = command
            .output_metadata
            .as_ref()
            .and_then(|metadata| metadata.raw_output_artifact_id.clone());
        let incarnation = command.output_metadata.as_ref().and_then(|metadata| metadata.incarnation.as_deref());
        record_resume_handle(&mut handles, id, incarnation, artifact, (true, position));
    }
    let has_old_sessions = history
        .iter()
        .enumerate()
        .fold(false, |found, (position, item)| {
            let observed_at = (false, position);
            let current = match item {
                ResponseItem::FunctionCallOutput {
                    call_id, output, ..
                } if unified_exec_call_ids.contains(call_id.as_str()) => {
                    output.body.to_text().is_some_and(|output| {
                        serde_json::from_str::<serde_json::Value>(&output)
                            .is_ok_and(|value| collect_command_receipt_handle(&value, observed_at, &mut handles))
                    })
                }
                // Script text cannot authenticate nested command receipts.
                // Conservatively invalidate; canonical command items supply handles.
                ResponseItem::CustomToolCallOutput { call_id, output, .. }
                | ResponseItem::FunctionCallOutput { call_id, output, .. }
                    if code_mode_call_ids.contains(call_id.as_str()) => output.body.to_text().is_some(),
                _ => false,
            };
            // Receipts before the recorded notice are covered by it. Historical
            // process IDs are excluded at admission.
            found || (current && recorded.is_none_or(|notice| position > notice))
        });
    if !has_old_sessions && recorded.is_none() && handles.is_empty() {
        return None;
    }
    // Process IDs are random, so ID order is not recency. Keep the most
    // recently observed handles and list them chronologically.
    let omitted = handles.len().saturating_sub(32);
    let mut recorded_handles = handles.into_iter().collect::<Vec<_>>();
    recorded_handles.sort_by_key(|(_, handle)| std::cmp::Reverse(handle.observed_at));
    recorded_handles.truncate(32);
    recorded_handles.reverse();
    let recorded_handles = recorded_handles.into_iter().map(|(session_id, handle)| {
        serde_json::json!({
            "session_id": session_id,
            "incarnation": handle.incarnation,
            "raw_output_artifact_id": handle.artifact,
        })
    }).collect::<Vec<_>>();
    let evidence = serde_json::json!({"recorded_process_handles": recorded_handles,
        "omitted_handle_count": omitted});
    let text = format!(
        "{UNIFIED_EXEC_RESUME_INVALIDATION_START}\n{PROCESSES_NOT_CARRIED_OVER}\n{evidence}\n{UNIFIED_EXEC_RESUME_INVALIDATION_END}"
    );
    if !has_old_sessions
        && let Some(notice) = recorded.map(|notice| &history[notice])
        && let ResponseItem::Message { content, .. } = notice
        && matches!(content.as_slice(), [ContentItem::InputText { text: recorded }] if *recorded == text)
    {
        return Some(notice.clone());
    }
    Some(ResponseItem::Message {
        id: None,
        role: "developer".to_string(),
        content: vec![ContentItem::InputText { text }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    })
}
/// Saved-output reference and latest observation of each recorded process
/// handle. Prefer the order of canonical lifecycle records
/// `(true, rollout position)` to receipt history `(false, history position)`.
type ResumeHandles = std::collections::BTreeMap<u32, ResumeHandle>;

struct ResumeHandle {
    incarnation: Option<uuid::Uuid>,
    artifact: Option<String>,
    observed_at: (bool, usize),
}

fn record_resume_handle(
    handles: &mut ResumeHandles,
    id: u32,
    incarnation: Option<&str>,
    artifact: Option<String>,
    observed_at: (bool, usize),
) {
    let incarnation = incarnation.and_then(|value| uuid::Uuid::parse_str(value).ok());
    let retained = handles.entry(id).or_insert(ResumeHandle {
        incarnation,
        artifact: None,
        observed_at,
    });
    // Never pair a saved output with another lifetime of the same numeric ID.
    // Receipt history is scanned last but cannot supersede a lifecycle record.
    let newer = observed_at >= retained.observed_at;
    if newer {
        retained.observed_at = observed_at;
    }
    // A start event has neither field. It must not erase a terminal
    // observation, nor may an artifact without a UUID borrow an unrelated one.
    if incarnation == retained.incarnation {
        if artifact.is_some() && (newer || retained.artifact.is_none()) {
            retained.artifact = artifact;
        }
    } else if (newer && incarnation.is_some())
        || (retained.incarnation.is_none() && retained.artifact.is_none())
    {
        retained.incarnation = incarnation;
        retained.artifact = artifact;
    }
}

fn collect_command_receipt_handle(
    value: &serde_json::Value,
    observed_at: (bool, usize),
    handles: &mut ResumeHandles,
) -> bool {
    // Raw command receipts omit these fields. Explicitly different owners are
    // not process handles, even when their JSON happens to contain session_id.
    if value
        .get("tool")
        .is_some_and(|tool| !matches!(tool.as_str(), Some("exec_command" | "write_stdin")))
        || value
            .get("namespace")
            .is_some_and(|namespace| !namespace.is_null())
    {
        return false;
    }
    let valid_id = |id: &serde_json::Value| id.as_u64().and_then(|id| u32::try_from(id).ok());
    // A returned handle is live even after process exit while pipes drain.
    // A historical polled handle alone is live only without terminal exit.
    let id = value.get("session_id").and_then(valid_id).or_else(|| {
        (value["process_exited"].as_bool() == Some(false))
            .then(|| value.get("polled_session_id").and_then(valid_id))
            .flatten()
    });
    let Some(id) = id else {
        return false;
    };
    let artifact = value["raw_output_artifact_id"]
        .as_str()
        .filter(|id| id.len() <= 160)
        .map(str::to_string);
    record_resume_handle(
        handles, id, value["session_capabilities"]["incarnation"].as_str(), artifact, observed_at,
    );
    true
}
