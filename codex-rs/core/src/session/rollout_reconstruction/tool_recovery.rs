//! Reconcile durable invocations and results; bound previews without shortening lookup keys.
use super::*;
use crate::session::resume_inventory::InvocationOccurrence;
use crate::stable_context::UNSETTLED_TOOLS_ITEM_ID_BASE;
use crate::tool_history::UNSETTLED_TOOLS_LOCATOR_PREFIX;

const UNSETTLED_TOOLS_GUIDANCE: &str =
    concat!(
        "Handler return is not durable result delivery. ",
        "These retained invocations have no available durable result; they may or may not have executed. ",
        "recorded_commands is what the recording shows below a call; patches are not in it. Inspect affected targets before retrying. Arguments are deliberately redacted. ",
        "Use resume_filter.occurrence on context:resume-state for one exact invocation, never a clipped call_id. ",
        "If omitted_count is nonzero, use read_file with the recovery_path; this reads retained history, never repeats an operation.",
    );

/// Recovery is derived from the existing durable invocation/result stream, not
/// handler-return notifications. A crash after effects but before result append
/// therefore leaves an unresolved invocation visible on resume.
pub(in crate::session) fn unsettled_tool_recovery_notice(
    items: &[RolloutItem],
) -> Option<ResponseItem> {
    let page = unsettled_tool_recovery_page(items, 0);
    if page["unresolved_count"] == 0 {
        // A fork can contain only a replacement checkpoint. Absence of its
        // original invocations is not proof that the inherited warning settled.
        return None;
    }
    Some(ResponseItem::Message {
        id: Some(codex_protocol::ResponseItemId::new(
            UNSETTLED_TOOLS_ITEM_ID_BASE,
        )),
        role: "developer".into(),
        phase: None,
        internal_chat_message_metadata_passthrough: None,
        content: vec![ContentItem::InputText {
            text: format!(
                "<unsettled_tool_recovery>\n{page}\n{UNSETTLED_TOOLS_GUIDANCE}\n</unsettled_tool_recovery>",
            ),
        }],
    })
}

pub(in crate::session) fn unsettled_tool_recovery_page(
    items: &[RolloutItem],
    offset: usize,
) -> serde_json::Value {
    let operations = unsettled_tool_recovery_entries(items);
    let count = operations.len();
    let mut operations = operations.skip(offset).take(8).collect::<Vec<_>>();
    recorded_work(items, &mut operations);
    let next = offset.saturating_add(operations.len());
    serde_json::json!({"operations": operations, "unresolved_count": count,
        "offset": offset, "omitted_count": count.saturating_sub(next),
        "recovery_path": (next < count).then(|| format!("{UNSETTLED_TOOLS_LOCATOR_PREFIX}{next}"))})
}

/// A stable world-state baseline may not write TurnContext before live work.
pub(in crate::session) fn recovery_item_turn(item: &RolloutItem) -> Option<&str> {
    match item {
        RolloutItem::TurnContext(context) => Some(&context.turn_id),
        RolloutItem::SamplingBoundary(boundary) => Some(&boundary.turn_id),
        RolloutItem::ResponseItem(response) => response.turn_id(),
        _ => None,
    }
}

pub(in crate::session) fn history_before_active_turn<'a>(
    items: &'a [RolloutItem],
    active_turn: &str,
) -> &'a [RolloutItem] {
    let boundary = items.iter().position(|item| recovery_item_turn(item) == Some(active_turn));
    &items[..boundary.unwrap_or(items.len())]
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum RecoveryCallKind {
    Function,
    Custom,
    ClientSearch,
}

struct PendingInvocation<T> {
    turn: Arc<str>,
    call_id: Arc<str>,
    cwd: Option<Arc<std::path::PathBuf>>,
    response: T,
}

pub(in crate::session) struct PendingToolRecovery<T> {
    pending: std::collections::BTreeMap<usize, PendingInvocation<T>>,
    unmatched: std::collections::HashMap<(Arc<str>, RecoveryCallKind, Arc<str>), Option<usize>>,
    previous_result: Option<(usize, Arc<str>)>,
    turn: Arc<str>,
    cwd: Option<Arc<std::path::PathBuf>>,
}

impl<T> Default for PendingToolRecovery<T> {
    fn default() -> Self {
        Self {
            pending: Default::default(),
            unmatched: Default::default(),
            previous_result: None,
            turn: Arc::from(""),
            cwd: None,
        }
    }
}

impl<T: std::borrow::Borrow<ResponseItem>> PendingToolRecovery<T> {
    fn finish_previous_result(&mut self, next: Option<&RolloutItem>) {
        if let Some((source, call_id)) = self.previous_result.take()
            && !matches!(next, Some(RolloutItem::ResponseItem(item))
                if crate::tool_history::is_model_delivery_unavailable_receipt(item, &call_id))
        {
            self.pending.remove(&source);
        }
    }

    pub(in crate::session) fn observe<'a>(
        &mut self,
        index: usize,
        item: &'a RolloutItem,
        call_filter: Option<&str>,
        retain: impl FnOnce(&'a ResponseItem) -> T,
    ) {
        self.finish_previous_result(Some(item));
        let response = match item {
            RolloutItem::TurnContext(context) => {
                self.turn = Arc::from(context.turn_id.as_str());
                self.cwd = Some(Arc::new(context.cwd.to_path_buf()));
                return;
            }
            RolloutItem::ResponseItem(response) => response,
            _ => return,
        };
        let (kind, call_id, is_call) = match response {
            ResponseItem::FunctionCall { call_id, .. } => {
                (RecoveryCallKind::Function, call_id, true)
            }
            ResponseItem::CustomToolCall { call_id, .. } => {
                (RecoveryCallKind::Custom, call_id, true)
            }
            ResponseItem::ToolSearchCall {
                call_id: Some(call_id),
                execution,
                ..
            } if execution == codex_protocol::models::CLIENT_TOOL_EXECUTION => (RecoveryCallKind::ClientSearch, call_id, true),
            ResponseItem::FunctionCallOutput {
                call_id, ..
            } => (RecoveryCallKind::Function, call_id, false),
            ResponseItem::CustomToolCallOutput {
                call_id, ..
            } => (RecoveryCallKind::Custom, call_id, false),
            ResponseItem::ToolSearchOutput {
                call_id: Some(call_id),
                execution,
                ..
            } if execution == codex_protocol::models::CLIENT_TOOL_EXECUTION => (RecoveryCallKind::ClientSearch, call_id, false),
            _ => return,
        };
        // Display prefixes are not lookup keys, even when a prefix is itself a valid call ID.
        if call_filter.is_some_and(|filter| call_id != filter) {
            return;
        }
        let call_id: Arc<str> = Arc::from(call_id.as_str());
        let turn = response.turn_id().map_or_else(|| Arc::clone(&self.turn), Arc::from);
        let key = (Arc::clone(&turn), kind, Arc::clone(&call_id));
        if is_call {
            self.pending.insert(index, PendingInvocation {
                turn, call_id, cwd: self.cwd.clone(), response: retain(response),
            });
            // Only a unique unmatched preceding invocation can own a result.
            self.unmatched.entry(key).and_modify(|prior| *prior = None).or_insert(Some(index));
        } else if let Some(Some(source)) = self.unmatched.remove(&key)
            && !crate::tool_history::is_unavailable_tool_result(response, None)
        {
            // Only the next typed item can be an adjacent host receipt. The
            // active-turn cutoff and EOF finish with no following item.
            self.previous_result = Some((source, call_id));
        }
    }

    pub(in crate::session) fn into_entries(mut self, preview: bool) -> impl ExactSizeIterator<Item = serde_json::Value> {
        self.finish_previous_result(None);
        self.pending.into_iter().rev().map(move |(index, pending)| recovery_entry(index, pending, preview))
    }
}

fn recovery_entry<T: std::borrow::Borrow<ResponseItem>>(
    index: usize,
    PendingInvocation { turn, call_id, cwd, response }: PendingInvocation<T>,
    preview: bool,
) -> serde_json::Value {
    use sha2::Digest;
    let bounded = |value: &str| value.chars().take(240).collect::<String>();
    let redacted_path = move |value: &str| {
        if value.contains("://") {
            url::Url::parse(value)
                .ok()
                .map(|url| {
                    format!(
                        "{}://{}",
                        url.scheme(),
                        url.host_str().unwrap_or("[redacted]")
                    )
                })
                .unwrap_or_else(|| "[redacted URI]".into())
        } else {
            bounded(value)
        }
    };
    let response = response.borrow();
    let (tool, argument_digest, args) = match response {
        ResponseItem::FunctionCall { name, namespace, arguments, .. }
        | ResponseItem::CustomToolCall { name, namespace, input: arguments, .. } => {
            let tool = namespace.as_ref()
                .map(|namespace| format!("{namespace}.{name}"))
                .unwrap_or_else(|| name.clone());
            let args = (arguments.len() <= 16 * 1024)
                .then(|| serde_json::from_str::<serde_json::Value>(arguments).ok())
                .flatten();
            (tool, sha2::Sha256::digest(arguments.as_bytes()), args)
        }
        ResponseItem::ToolSearchCall { arguments, .. } => (
            "tool_search".to_owned(),
            sha2::Sha256::digest(arguments.to_string().as_bytes()),
            None,
        ),
        _ => unreachable!("only invocations enter pending"),
    };
    let field = |keys: &[&str]| {
        let args = args.as_ref()?;
        keys.iter().find_map(|key| args.get(*key).and_then(serde_json::Value::as_str))
    };
    let cwd = cwd.as_deref().map(|path| path.to_string_lossy()).unwrap_or_default();
    let displayed = if preview { bounded(&call_id) } else { call_id.to_string() };
    serde_json::json!({
        "turn_id": bounded(&turn), "call_id": displayed, "rollout_item_index": index,
        "call_id_truncated": displayed.len() != call_id.len(),
        "occurrence": InvocationOccurrence::new(index, &turn, response),
        "tool": bounded(&tool),
        "cwd": redacted_path(field(&["workdir", "cwd"]).unwrap_or(&cwd)),
        "target": field(&["path", "target"]).map(redacted_path),
        "invocation_sha256": hex::encode(argument_digest),
        "status": "result_not_durably_available_effects_unknown",
        "outcome_unknown": true,
        "retry_safe": false,
    })
}

/// The newest commands that the recording has below each of these calls, in the order of their
/// start, and whether all of them only read.
fn recorded_work(items: &[RolloutItem], entries: &mut [serde_json::Value]) {
    use codex_protocol::parse_command::ParsedCommand;
    const MAX_COMMANDS: usize = 8;
    for entry in entries {
        if entry["call_id_truncated"] == true {
            continue;
        }
        let Some(call_id) = entry["call_id"].as_str().map(str::to_owned) else { continue };
        let first = entry["rollout_item_index"].as_u64().and_then(|index| usize::try_from(index).ok()).unwrap_or_default();
        let mut commands = Vec::<(&str, serde_json::Value)>::new();
        let mut only_reads = true;
        for item in items.iter().skip(first) {
            let (RolloutItem::EventMsg(EventMsg::ItemStarted(ItemStartedEvent { item: work, .. }))
                | RolloutItem::EventMsg(EventMsg::ItemCompleted(ItemCompletedEvent { item: work, .. }))) = item
            else {
                continue;
            };
            let codex_protocol::items::TurnItem::CommandExecution(command) = work else {
                // Anything else below the call can have changed something.
                continue;
            };
            if command.parent_call_id.as_deref() != Some(call_id.as_str()) {
                continue;
            }
            only_reads &= !command.parsed_cmd.is_empty()
                && !command.parsed_cmd.iter().any(|part| matches!(part, ParsedCommand::Unknown { .. }));
            let text = match codex_shell_command::parse_command::extract_shell_command(&command.command) {
                Some((_, script)) => script.to_owned(),
                None => command.command.join(" "),
            };
            let mut row = serde_json::json!({
                "command": crate::unified_exec::process_inventory::command_preview(&text),
                "end": command.exit_code.map_or_else(|| "not recorded".into(), |code| serde_json::json!({"exit_code": code})),
            });
            if let Some(log) = command.output_metadata.as_ref().and_then(|metadata| metadata.raw_output_artifact_id.as_ref()) {
                row["log"] = log.as_str().into();
            }
            match commands.iter_mut().find(|(id, _)| *id == command.id) {
                Some((_, known)) => *known = row,
                None => commands.push((&command.id, row)),
            }
        }
        if commands.is_empty() {
            continue;
        }
        let omitted = commands.len().saturating_sub(MAX_COMMANDS);
        entry["recorded_commands"] = commands.drain(omitted..).map(|(_, row)| row).collect();
        entry["recorded_commands_only_read"] = only_reads.into();
        if omitted > 0 {
            entry["earlier_recorded_commands"] = omitted.into();
        }
    }
}

pub(in crate::session) fn unsettled_tool_recovery_entries(
    items: &[RolloutItem],
) -> impl ExactSizeIterator<Item = serde_json::Value> + '_ {
    let mut recovery = PendingToolRecovery::default();
    for (index, item) in items.iter().enumerate() {
        recovery.observe(index, item, None, |response| response);
    }
    recovery.into_entries(true)
}

impl Session {
    /// Cold, explicitly requested recovery from the existing durable stream.
    /// No artifact writes or retained raw invocation copies are added to resume.
    pub(crate) async fn read_unsettled_tool_recovery(
        &self,
        offset: usize,
        active_turn: &str,
    ) -> Result<String, String> {
        let path = self
            .current_rollout_path()
            .await
            .map_err(|error| error.to_string())?;
        let (mut items, _, parse_errors) =
            codex_rollout::RolloutRecorder::load_rollout_items(&path)
                .await
                .map_err(|error| error.to_string())?;
        // Live calls still have an owner, including the recovery call itself.
        let history_end = history_before_active_turn(&items, active_turn).len();
        tokio::task::spawn_blocking(move || {
            // Inherited notices attest global source gaps even if the active
            // turn cutoff would otherwise hide their replacement checkpoint.
            let complete = parse_errors == 0 && codex_rollout::ensure_rollout_source_integrity(&items).is_ok();
            items.truncate(history_end);
            let mut page = unsettled_tool_recovery_page(&items, offset);
            page["rollout_parse_errors"] = serde_json::json!(parse_errors);
            page["history_complete"] = serde_json::json!(complete);
            page.to_string()
        })
        .await
        .map_err(|error| error.to_string())
    }
}
