use super::*;
use crate::context::world_state::WorldStateSnapshot;
use crate::thread_rollout_truncation::is_recorded_user_message;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ContentItem;
use codex_conversation::plan_store::RestoredPlanLineage;
use codex_protocol::plan_tool::UpdatePlanArgs;
use codex_protocol::protocol::SessionContextWindow;
use std::collections::HashMap;
use std::collections::HashSet;
use uuid::Uuid;

const UNIFIED_EXEC_RESUME_INVALIDATION_START: &str = "<unified_exec_resume_invalidated>";

/// Recovery is derived from the existing durable invocation/result stream, not
/// handler-return notifications. A crash after effects but before result append
/// therefore leaves an unresolved invocation visible on resume.
pub(super) fn append_unsettled_tool_recovery(
    history: &mut Vec<ResponseItem>,
    items: &[RolloutItem],
) {
    let page = unsettled_tool_recovery_page(items, 0);
    if page["unresolved_count"] == 0 {
        // A fork can contain only a replacement checkpoint. Absence of its
        // original invocations is not proof that the inherited warning settled.
        return;
    }
    let notice = ResponseItem::Message {
        id: Some(codex_protocol::ResponseItemId::new(
            "msg_sctx_unsettled_tools",
        )),
        role: "developer".into(),
        phase: None,
        internal_chat_message_metadata_passthrough: None,
        content: vec![ContentItem::InputText {
            text: format!(
                "<unsettled_tool_recovery>\n{page}\nHandler return is not durable result delivery. These retained invocations have no available durable result; they may or may not have executed. Inspect affected targets before retrying. Null environment means the resolved environment was not recorded. Arguments are deliberately redacted. If omitted_count is nonzero, use read_file with the recovery_path and omit environment_id; this reads retained history, never repeats an operation.\n</unsettled_tool_recovery>",
            ),
        }],
    };
    // Reopening unchanged durable source must not grow its warning. A fork
    // may omit invocations represented only by an inherited notice, however,
    // so a different snapshot cannot silently settle that older uncertainty.
    if history.iter().any(|item| {
        crate::stable_context::is_unsettled_tool_recovery_notice(item)
            && matches!((item, &notice),
                (ResponseItem::Message { content: old, .. }, ResponseItem::Message { content: new, .. })
                    if old == new)
    }) {
        return;
    }
    history.push(notice);
}

pub(super) fn unsettled_tool_recovery_page(
    items: &[RolloutItem],
    offset: usize,
) -> serde_json::Value {
    let operations = unsettled_tool_recovery_entries(items);
    let count = operations.len();
    let operations = operations.skip(offset).take(8).collect::<Vec<_>>();
    let next = offset.saturating_add(operations.len());
    serde_json::json!({"operations": operations, "unresolved_count": count,
        "offset": offset, "omitted_count": count.saturating_sub(next),
        "recovery_path": (next < count).then(|| format!("context:unsettled-tools/{next}"))})
}

/// A stable world-state baseline may not write TurnContext before live work.
pub(super) fn recovery_item_turn(item: &RolloutItem) -> Option<&str> {
    match item {
        RolloutItem::TurnContext(context) => context.turn_id.as_deref(),
        RolloutItem::SamplingBoundary(boundary) => boundary.turn_id.as_deref(),
        RolloutItem::ResponseItem(response) => response.turn_id(),
        _ => None,
    }
}

pub(super) fn history_before_active_turn<'a>(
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

pub(super) struct PendingToolRecovery<T> {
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
                if crate::tools::registry::is_model_delivery_unavailable_receipt(item, &call_id))
        {
            self.pending.remove(&source);
        }
    }

    pub(super) fn observe<'a>(
        &mut self,
        index: usize,
        item: &'a RolloutItem,
        call_filter: Option<&str>,
        retain: impl FnOnce(&'a ResponseItem) -> T,
    ) {
        self.finish_previous_result(Some(item));
        let response = match item {
            RolloutItem::TurnContext(context) => {
                self.turn = Arc::from(context.turn_id.as_deref().unwrap_or_default());
                self.cwd = Some(Arc::new(context.cwd.to_path_buf()));
                return;
            }
            RolloutItem::ResponseItem(response) => response,
            _ => return,
        };
        let (kind, call_id, is_call, output) = match response {
            ResponseItem::FunctionCall { call_id, .. } => {
                (RecoveryCallKind::Function, call_id, true, None)
            }
            ResponseItem::CustomToolCall { call_id, .. } => {
                (RecoveryCallKind::Custom, call_id, true, None)
            }
            ResponseItem::ToolSearchCall {
                call_id: Some(call_id),
                execution,
                ..
            } if execution == "client" => (RecoveryCallKind::ClientSearch, call_id, true, None),
            ResponseItem::FunctionCallOutput {
                call_id, output, ..
            } => (RecoveryCallKind::Function, call_id, false, Some(output)),
            ResponseItem::CustomToolCallOutput {
                call_id, output, ..
            } => (RecoveryCallKind::Custom, call_id, false, Some(output)),
            ResponseItem::ToolSearchOutput {
                call_id: Some(call_id),
                execution,
                ..
            } if execution == "client" => (RecoveryCallKind::ClientSearch, call_id, false, None),
            _ => return,
        };
        // Match the inventory's bounded display identifier, but reconcile
        // results with the original untruncated identity.
        if call_filter.is_some_and(|filter| !call_id.chars().take(240).eq(filter.chars())) {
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
            && !crate::tool_occurrence::is_missing_result(response)
            && !output.and_then(|output| output.body.to_text()).is_some_and(|text|
                text == "Tool execution completed, but its full result could not be preserved for model delivery.")
        {
            // Only the next typed item can be an adjacent host receipt. The
            // active-turn cutoff and EOF finish with no following item.
            self.previous_result = Some((source, call_id));
        }
    }

    pub(super) fn into_entries(mut self) -> impl ExactSizeIterator<Item = serde_json::Value> {
        self.finish_previous_result(None);
        self.pending.into_iter().rev().map(|(index, pending)| recovery_entry(index, pending))
    }
}

fn recovery_entry<T: std::borrow::Borrow<ResponseItem>>(
    index: usize,
    PendingInvocation { turn, call_id, cwd, response }: PendingInvocation<T>,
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
    serde_json::json!({
        "turn_id": bounded(&turn), "call_id": bounded(&call_id), "rollout_item_index": index,
        "tool": bounded(&tool),
        "environment": field(&["environment_id"]).map(bounded),
        "cwd": redacted_path(field(&["workdir", "cwd"]).unwrap_or(&cwd)),
        "target": field(&["path", "target"]).map(redacted_path),
        "invocation_sha256": hex::encode(argument_digest),
        "status": "result_not_durably_available_effects_unknown",
        "outcome_unknown": true,
        "retry_safe": false,
    })
}

pub(super) fn unsettled_tool_recovery_entries(
    items: &[RolloutItem],
) -> impl ExactSizeIterator<Item = serde_json::Value> + '_ {
    let mut recovery = PendingToolRecovery::default();
    for (index, item) in items.iter().enumerate() {
        recovery.observe(index, item, None, |response| response);
    }
    recovery.into_entries()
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
        items.truncate(history_end);
        tokio::task::spawn_blocking(move || {
            let mut page = unsettled_tool_recovery_page(&items, offset);
            page["rollout_parse_errors"] = serde_json::json!(parse_errors);
            page["history_complete"] = serde_json::json!(parse_errors == 0);
            page.to_string()
        })
        .await
        .map_err(|error| error.to_string())
    }
}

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

pub(super) fn historical_process_ids(items: &[RolloutItem]) -> HashSet<u32> {
    fn text_ids(text: &str, ids: &mut HashSet<u32>) {
        for prefix in [
            "Running command session_id: ",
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

// Return value of `Session::reconstruct_history_from_rollout`, bundling the rebuilt history with
// the resume/fork hydration metadata derived from the same replay.
#[derive(Debug)]
pub(super) struct RolloutReconstruction {
    pub(super) history: Vec<ResponseItem>,
    pub(super) reasoning_generations: Vec<codex_protocol::protocol::ReasoningGenerationItem>,
    pub(super) plan: Option<UpdatePlanArgs>,
    pub(super) plan_lineage: Option<RestoredPlanLineage>,

    pub(super) previous_turn_settings: Option<PreviousTurnSettings>,
    pub(super) reference_context_item: Option<TurnContextItem>,
    pub(super) world_state_baseline: Option<WorldStateSnapshot>,
    pub(super) additional_context: crate::state::AdditionalContextStore,
    pub(super) repository_sources: Option<serde_json::Value>,
    pub(super) window_number: u64,
    pub(super) first_window_id: Option<Uuid>,
    pub(super) previous_window_id: Option<Uuid>,
    pub(super) window_id: Option<Uuid>,
}


pub(super) fn append_unified_exec_resume_invalidation_with_rollout(
    history: &mut Vec<ResponseItem>,
    rollout: &[RolloutItem],
) {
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
    for (position, item) in history.iter().enumerate() {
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
                    record_resume_handle(&mut handles, id, artifact, (false, position));
                }
            }
        }
    }
    // Canonical lifecycle items are host-produced and persisted independently
    // of script text. Never infer nested handles/artifacts from printed JSON.
    for (position, item) in rollout.iter().enumerate() {
        let Some((id, command)) = recorded_native_command_process(item)
        else {
            continue;
        };
        let artifact = command
            .output_metadata
            .as_ref()
            .and_then(|metadata| metadata.raw_output_artifact_id.clone());
        record_resume_handle(&mut handles, id, artifact, (true, position));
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
            found || current
        });
    // Replace earlier runtime notices so this notice scopes invalidation to the
    // current resume boundary. Historical process IDs are excluded at admission.
    let mut had_notice = false;
    history.retain(|item| {
        let is_notice = is_unified_exec_resume_invalidation(item);
        had_notice |= is_notice;
        !is_notice && !crate::unified_exec::process_inventory::is_process_inventory(item)
    });
    if !has_old_sessions && !had_notice && handles.is_empty() {
        return;
    }
    // Process IDs are random, so ID order is not recency. Keep the most
    // recently observed handles and list them chronologically.
    let omitted = handles.len().saturating_sub(32);
    let mut recorded_handles = handles.into_iter().collect::<Vec<_>>();
    recorded_handles.sort_by_key(|(_, (_, observed_at))| std::cmp::Reverse(*observed_at));
    recorded_handles.truncate(32);
    recorded_handles.reverse();
    let recorded_handles = recorded_handles.into_iter().map(|(session_id, (artifact_id, _))| {
        serde_json::json!({"session_id": session_id, "raw_output_artifact_id": artifact_id})
    }).collect::<Vec<_>>();
    let evidence = serde_json::json!({"recorded_process_handles": recorded_handles,
        "omitted_handle_count": omitted});
    let text = format!(
        "{UNIFIED_EXEC_RESUME_INVALIDATION_START}\n\
Process session IDs recorded before this thread was resumed or forked are not live in this process owner. \
Do not poll those old sessions. \
Newly returned session IDs are valid and do not reuse recorded process IDs. \
This includes sessions in nested code-mode command receipts. Live cell execution from before \
that boundary cannot be resumed. Only durably retained terminal receipts may be recoverable through wait; \
do not restart work to recreate evidence. Invalidation does not establish \
whether a command completed or was terminated; retain its recorded output and recovery references, \
and re-establish uncertain effects before repeating it. \
Start another process only when the current task still requires execution; \
do not rerun completed commands merely because this thread was resumed or forked.\n\
Recorded process handles and saved output references (historical evidence, not a crash-time inventory):\n\
{evidence}\n\
</unified_exec_resume_invalidated>"
    );
    history.push(ResponseItem::Message {
        id: None,
        role: "developer".to_string(),
        content: vec![ContentItem::InputText { text }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    });
}
/// Saved-output reference and latest observation of each recorded process
/// handle. Prefer the order of canonical lifecycle records
/// `(true, rollout position)` to receipt history `(false, history position)`.
type ResumeHandles = std::collections::BTreeMap<u32, (Option<String>, (bool, usize))>;

fn record_resume_handle(
    handles: &mut ResumeHandles,
    id: u32,
    artifact: Option<String>,
    observed_at: (bool, usize),
) {
    let retained = handles.entry(id).or_insert((None, observed_at));
    retained.1 = retained.1.max(observed_at);
    if artifact.is_some() {
        retained.0 = artifact;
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
    record_resume_handle(handles, id, artifact, observed_at);
    true
}

#[derive(Debug, Clone, Copy)]
struct ReconstructedWindow {
    number: u64,
    first_id: Option<Uuid>,
    previous_id: Option<Uuid>,
    id: Option<Uuid>,
}

#[derive(Debug, Default)]
enum TurnReferenceContextItem {
    /// No `TurnContextItem` has been seen for this replay span yet.
    ///
    /// This differs from `Cleared`: `NeverSet` means there is no evidence this turn ever
    /// established a baseline, while `Cleared` means a baseline existed and a later compaction
    /// invalidated it. Only the latter must emit an explicit clearing segment for resume/fork
    /// hydration.
    #[default]
    NeverSet,
    /// A previously established baseline was invalidated by later compaction.
    Cleared,
    /// The latest baseline established by this replay span.
    Latest(Box<TurnContextItem>),
}

#[derive(Debug, Default)]
struct ActiveReplaySegment<'a> {
    turn_id: Option<String>,
    plan: Option<UpdatePlanArgs>,
    counts_as_user_turn: bool,
    previous_turn_settings: Option<PreviousTurnSettings>,
    reference_context_item: TurnReferenceContextItem,
    world_state_replay: Vec<&'a RolloutItem>,
    history_effect_indexes: Vec<usize>,
    replacement_checkpoint: Option<ReplacementCheckpoint<'a>>,
    window: Option<ReconstructedWindow>,
}

#[derive(Debug)]
struct ReplacementCheckpoint<'a> {
    history: &'a [ResponseItem],
    suffix: &'a [RolloutItem],
}

struct FinalizedReplayState<'items, 'state> {
    plan: &'state mut Option<UpdatePlanArgs>,
    base_replacement_history: &'state mut Option<ReplacementCheckpoint<'items>>,
    rollout_suffix: &'state mut &'items [RolloutItem],
    discarded_history_effect_indexes: &'state mut HashSet<usize>,
    previous_turn_settings: &'state mut Option<PreviousTurnSettings>,
    reference_context_item: &'state mut TurnReferenceContextItem,
    world_state_replay: &'state mut Vec<&'items RolloutItem>,
    window: &'state mut Option<ReconstructedWindow>,
    pending_rollback_turns: &'state mut usize,
}

fn turn_ids_are_compatible(active_turn_id: Option<&str>, item_turn_id: Option<&str>) -> bool {
    active_turn_id
        .is_none_or(|turn_id| item_turn_id.is_none_or(|item_turn_id| item_turn_id == turn_id))
}

fn finalize_active_segment<'a>(
    active_segment: ActiveReplaySegment<'a>,
    state: FinalizedReplayState<'a, '_>,
) {
    let FinalizedReplayState {
        plan,
        base_replacement_history,
        rollout_suffix,
        discarded_history_effect_indexes,
        previous_turn_settings,
        reference_context_item,
        world_state_replay,
        window,
        pending_rollback_turns,
    } = state;
    // Rollback drops the newest surviving instruction turns. Skip whole
    // segments, including steering and records owned by turns being removed.
    if *pending_rollback_turns > 0 {
        discarded_history_effect_indexes.extend(active_segment.history_effect_indexes);
        if active_segment.counts_as_user_turn {
            *pending_rollback_turns -= 1;
        }
        return;
    }
    // A full snapshot after the latest compaction still establishes context when
    // a fork filters out the agent/mail input that originally started this turn.
    // It must not create an extra user-turn boundary for rollback.
    let has_context_baseline = active_segment.counts_as_user_turn
        || active_segment
            .world_state_replay
            .iter()
            .take_while(|item| !matches!(item, RolloutItem::Compacted(_)))
            .any(|item| matches!(item, RolloutItem::WorldState(state) if state.full));
    world_state_replay.extend(active_segment.world_state_replay);
    if plan.is_none() {
        *plan = active_segment.plan;
    }
    // A surviving replacement-history checkpoint is a complete history base. Once we
    // know the newest surviving one, older rollout items do not affect rebuilt history.
    if base_replacement_history.is_none()
        && let Some(checkpoint) = active_segment.replacement_checkpoint
    {
        *rollout_suffix = checkpoint.suffix;
        *base_replacement_history = Some(checkpoint);
    }

    if window.is_none() {
        *window = active_segment.window;
    }
    // Restore settings from the newest surviving context baseline.
    if previous_turn_settings.is_none() && has_context_baseline {
        *previous_turn_settings = active_segment.previous_turn_settings;
    }

    // `reference_context_item` comes from the newest surviving context baseline, or
    // from a surviving compaction that explicitly cleared that baseline.
    if matches!(reference_context_item, TurnReferenceContextItem::NeverSet)
        && (has_context_baseline
            || matches!(
                active_segment.reference_context_item,
                TurnReferenceContextItem::Cleared
            ))
    {
        *reference_context_item = active_segment.reference_context_item;
    }
}

impl Session {
    pub(super) async fn reconstruct_history_from_rollout(
        &self,
        turn_context: &TurnContext,
        rollout_items: &[RolloutItem],
        recovery_marker: Option<(usize, &mut ResponseItem)>,
    ) -> RolloutReconstruction {
        Self::reconstruct_rollout(
            rollout_items,
            turn_context.model_info.truncation_policy.into(),
            recovery_marker,
        )
    }

    fn reconstruct_rollout(
        rollout_items: &[RolloutItem],
        truncation_policy: codex_utils_output_truncation::TruncationPolicy,
        recovery_marker: Option<(usize, &mut ResponseItem)>,
    ) -> RolloutReconstruction {
        // A loader diagnostic describes gaps in the entire source, including missing
        // rollback markers. It must not acquire the lifecycle of whichever turn was
        // last in that source. A fresh load supersedes a checkpoint's older notice.
        let reconstruction_notice = rollout_items.iter().rev().find_map(|item| match item {
            RolloutItem::ResponseItem(item)
                if codex_rollout::is_rollout_reconstruction_notice(item) =>
            {
                Some(item)
            }
            RolloutItem::Compacted(compacted) => compacted
                .replacement_history
                .iter()
                .rev()
                .find(|item| codex_rollout::is_rollout_reconstruction_notice(item)),
            _ => None,
        });
        // Replay metadata should already match the shape of the future lazy reverse loader, even
        // while history materialization still uses an eager bridge. Scan newest-to-oldest,
        // stopping once a surviving replacement-history checkpoint and the required resume metadata
        // are both known; then replay only the buffered surviving tail forward to preserve exact
        // history semantics.
        let initial_window = rollout_items.iter().find_map(|item| match item {
            RolloutItem::SessionMeta(session_meta) => session_meta
                .meta
                .context_window
                .as_ref()
                .and_then(reconstructed_window_from_session_context_window),
            _ => None,
        });
        let mut base_replacement_history = None;
        let mut plan = None;
        let has_plan_updates = rollout_items.iter().any(|item| {
            matches!(item, RolloutItem::EventMsg(EventMsg::PlanUpdate(_)))
        });
        // A delta can depend on records older than the model-history checkpoint.
        let has_plan_history = rollout_items.iter().any(|item| {
            matches!(item, RolloutItem::ResponseItem(response)
                if crate::plan_store::PlanHistoryReplay::is_record(response))
        });
        let mut previous_turn_settings = None;
        let mut reference_context_item = TurnReferenceContextItem::NeverSet;
        let mut world_state_replay = Vec::new();
        let mut window = None;
        let mut started_turn = None;
        let mut owned_user_item_indexes = HashSet::new();
        let mut implicit_user_boundaries = HashSet::new();
        let mut pending_implicit_inputs = HashMap::new();
        let mut in_review = false;
        let mut saw_review_entry = false;
        let mut review_marker_gap = false;
        let mut review_plan_indexes = HashSet::new();
        let mut review_turn_start = 0;
        for (index, item) in rollout_items.iter().enumerate() {
            // Only canonical review lifecycle items establish foreign plan ownership.
            match item {
                RolloutItem::EventMsg(EventMsg::ItemCompleted(event))
                    if matches!(&event.item, TurnItem::EnteredReviewMode(_)) =>
                {
                    in_review = true;
                    saw_review_entry = true;
                }
                RolloutItem::EventMsg(EventMsg::ItemCompleted(event))
                    if matches!(&event.item, TurnItem::ExitedReviewMode(_)) =>
                {
                    if !saw_review_entry {
                        review_marker_gap = true;
                        // Entry is missing: this interval cannot prove plan ownership.
                        review_plan_indexes.extend(review_turn_start..index);
                    }
                    in_review = false;
                }
                RolloutItem::EventMsg(EventMsg::TurnStarted(_)) => {
                    review_marker_gap |= in_review;
                    in_review = false;
                    saw_review_entry = false;
                    review_turn_start = index;
                }
                RolloutItem::EventMsg(EventMsg::PlanUpdate(_))
                | RolloutItem::ResponseItem(_)
                | RolloutItem::Compacted(_) if in_review => {
                    review_plan_indexes.insert(index);
                }
                _ => {}
            }
            match item {
                RolloutItem::EventMsg(EventMsg::TurnStarted(event)) => {
                    pending_implicit_inputs.clear();
                    started_turn = Some(event.turn_id.as_str());
                }
                RolloutItem::EventMsg(EventMsg::TurnComplete(event) | EventMsg::ImportedTurnClosed(event))
                    if started_turn == Some(event.turn_id.as_str()) =>
                {
                    started_turn = None;
                }
                RolloutItem::EventMsg(EventMsg::TurnAborted(event))
                    if event.turn_id.as_deref().is_none_or(|id| started_turn == Some(id)) =>
                {
                    started_turn = None;
                }
                RolloutItem::ResponseItem(response) if started_turn.is_none() => {
                    if is_recorded_user_message(response) && let Some(id) = response.id() {
                        pending_implicit_inputs.insert(id.as_str(), index);
                    }
                }
                RolloutItem::EventMsg(EventMsg::ItemCompleted(event)) => {
                    if let TurnItem::UserMessage(user) = &event.item
                        && crate::event_mapping::is_user_input_item_id(&user.id)
                    {
                        if started_turn.is_none() {
                            // Raw input precedes the completed item. Include both
                            // when a canonical input has no explicit start.
                            let boundary = pending_implicit_inputs.remove(user.id.as_str()).unwrap_or(index);
                            implicit_user_boundaries.insert(boundary);
                        }
                        if started_turn.is_none_or(|id| id == event.turn_id.as_str()) {
                            owned_user_item_indexes.insert(index);
                        }
                    }
                }
                _ => {}
            }
        }
        review_marker_gap |= in_review;
        // Rollback is "drop the newest N user turns". While scanning in reverse, that becomes
        // "skip the next N user-turn segments we finalize".
        let mut pending_rollback_turns = 0usize;
        // Reverse replay owns rollback decisions. Track model-history effects from discarded
        // segments so the forward materialization pass does not reapply those effects or the
        // rollback event after metadata replay has already consumed it.
        let mut discarded_history_effect_indexes = HashSet::new();
        // Borrowed suffix of rollout items newer than the newest surviving replacement-history
        // checkpoint. If no such checkpoint exists, this remains the full rollout.
        let mut rollout_suffix = rollout_items;
        // Reverse replay accumulates rollout items into the newest in-progress turn segment until
        // we hit its matching `TurnStarted`, at which point the segment can be finalized.
        let mut active_segment: Option<ActiveReplaySegment<'_>> = None;

        for (index, item) in rollout_items.iter().enumerate().rev() {
            match item {
                RolloutItem::EventMsg(EventMsg::PlanUpdate(update)) => {
                    if review_plan_indexes.contains(&index) {
                        continue;
                    }
                    let active_segment =
                        active_segment.get_or_insert_with(ActiveReplaySegment::default);
                    // The newest committed update survives compaction, but belongs
                    // to its turn so rollback can discard it with that turn, including
                    // the later forward lineage pass's event corroboration.
                    active_segment.history_effect_indexes.push(index);
                    if active_segment.plan.is_none() {
                        active_segment.plan = Some(update.clone());
                    }
                }
                RolloutItem::Compacted(compacted) => {
                    let active_segment =
                        active_segment.get_or_insert_with(ActiveReplaySegment::default);
                    active_segment.history_effect_indexes.push(index);
                    active_segment.world_state_replay.push(item);
                    if active_segment.window.is_none()
                        && let Some(window_number) = compacted.window_number
                    {
                        active_segment.window = Some(ReconstructedWindow {
                            number: window_number,
                            first_id: compacted.first_window_id.as_deref().and_then(parse_uuid_v7),
                            previous_id: compacted
                                .previous_window_id
                                .as_deref()
                                .and_then(parse_uuid_v7),
                            id: compacted.window_id.as_deref().and_then(parse_uuid_v7),
                        });
                    }
                    // Looking backward, compaction clears any older baseline unless a newer
                    // `TurnContextItem` in this same segment has already re-established it.
                    if matches!(
                        active_segment.reference_context_item,
                        TurnReferenceContextItem::NeverSet
                    ) {
                        active_segment.reference_context_item = TurnReferenceContextItem::Cleared;
                    }
                    if active_segment.replacement_checkpoint.is_none() {
                        active_segment.replacement_checkpoint = Some(ReplacementCheckpoint {
                            history: &compacted.replacement_history,
                            suffix: &rollout_items[index + 1..],
                        });
                    }
                }
                RolloutItem::EventMsg(EventMsg::ThreadRolledBack(rollback)) => {
                    discarded_history_effect_indexes.insert(index);
                    pending_rollback_turns = pending_rollback_turns.saturating_add(
                        usize::try_from(rollback.num_turns).unwrap_or(usize::MAX),
                    );
                }
                RolloutItem::EventMsg(EventMsg::ItemCompleted(_))
                    if owned_user_item_indexes.contains(&index) =>
                {
                    active_segment
                        .get_or_insert_with(ActiveReplaySegment::default)
                        .counts_as_user_turn = true;
                }
                RolloutItem::TurnContext(ctx) => {
                    let active_segment =
                        active_segment.get_or_insert_with(ActiveReplaySegment::default);
                    // Context metadata can attach to a turn without making it
                    // a rollback boundary.
                    if active_segment.turn_id.is_none() {
                        active_segment.turn_id = ctx.turn_id.clone();
                    }
                    if turn_ids_are_compatible(
                        active_segment.turn_id.as_deref(),
                        ctx.turn_id.as_deref(),
                    ) {
                        active_segment.previous_turn_settings = Some(PreviousTurnSettings {
                            model: ctx.model.clone(),
                            comp_hash: ctx.comp_hash.clone(),
                        });
                        if matches!(
                            active_segment.reference_context_item,
                            TurnReferenceContextItem::NeverSet
                        ) {
                            active_segment.reference_context_item =
                                if ctx.context_provenance.is_some() {
                                    TurnReferenceContextItem::Latest(Box::new(ctx.clone()))
                                } else {
                                    // Without provenance the complete transmitted
                                    // model-visible baseline is not established.
                                    TurnReferenceContextItem::Cleared
                                };
                        }
                    }
                }
                RolloutItem::SamplingBoundary(boundary) => {
                    if boundary.unresolved_context {
                        let active_segment =
                            active_segment.get_or_insert_with(ActiveReplaySegment::default);
                        if matches!(
                            active_segment.reference_context_item,
                            TurnReferenceContextItem::NeverSet
                        ) {
                            active_segment.reference_context_item =
                                TurnReferenceContextItem::Cleared;
                        }
                    }
                }
                RolloutItem::WorldState(_) => {
                    let active_segment =
                        active_segment.get_or_insert_with(ActiveReplaySegment::default);
                    active_segment.world_state_replay.push(item);
                }
                RolloutItem::EventMsg(EventMsg::TurnStarted(event)) => {
                    // `TurnStarted` is the oldest boundary of the active reverse segment.
                    if active_segment.as_ref().is_some_and(|active_segment| {
                        turn_ids_are_compatible(
                            active_segment.turn_id.as_deref(),
                            Some(event.turn_id.as_str()),
                        )
                    }) && let Some(active_segment) = active_segment.take()
                    {
                        finalize_active_segment(
                            active_segment,
                            FinalizedReplayState {
                                plan: &mut plan,
                                base_replacement_history: &mut base_replacement_history,
                                rollout_suffix: &mut rollout_suffix,
                                discarded_history_effect_indexes:
                                    &mut discarded_history_effect_indexes,
                                previous_turn_settings: &mut previous_turn_settings,
                                reference_context_item: &mut reference_context_item,
                                world_state_replay: &mut world_state_replay,
                                window: &mut window,
                                pending_rollback_turns: &mut pending_rollback_turns,
                            },
                        );
                    }
                }
                RolloutItem::ResponseItem(response_item) => {
                    let active_segment =
                        active_segment.get_or_insert_with(ActiveReplaySegment::default);
                    active_segment.history_effect_indexes.push(index);
                    // The raw input can survive interruption between its append
                    // and publication of the corresponding item completion.
                    active_segment.counts_as_user_turn |=
                        is_recorded_user_message(response_item)
                            || matches!(response_item, ResponseItem::AgentMessage { .. });
                }
                RolloutItem::ReasoningGeneration(_) => {
                    active_segment
                        .get_or_insert_with(ActiveReplaySegment::default)
                        .history_effect_indexes
                        .push(index);
                }
                RolloutItem::ContextReplay { .. } | RolloutItem::SessionDiagnostics(_) => {}
                RolloutItem::AdditionalContextState { .. } => {
                    active_segment
                        .get_or_insert_with(ActiveReplaySegment::default)
                        .history_effect_indexes
                        .push(index);
                }
                RolloutItem::EventMsg(_)
                | RolloutItem::SessionMeta(_)
                | RolloutItem::ToolManifest(_)
                | RolloutItem::InterAgentCommunicationMetadata { .. } => {}
            }

            // An implicit turn has an accepted native input but no explicit start.
            if implicit_user_boundaries.contains(&index)
                && let Some(active_segment) = active_segment.take()
            {
                finalize_active_segment(
                    active_segment,
                    FinalizedReplayState {
                        plan: &mut plan,
                        base_replacement_history: &mut base_replacement_history,
                        rollout_suffix: &mut rollout_suffix,
                        discarded_history_effect_indexes:
                            &mut discarded_history_effect_indexes,
                        previous_turn_settings: &mut previous_turn_settings,
                        reference_context_item: &mut reference_context_item,
                        world_state_replay: &mut world_state_replay,
                        window: &mut window,
                        pending_rollback_turns: &mut pending_rollback_turns,
                    },
                );
            }

            if !has_plan_history
                && base_replacement_history.is_some()
                && previous_turn_settings.is_some()
                && !matches!(reference_context_item, TurnReferenceContextItem::NeverSet)
                && window.is_some()
                && (plan.is_some() || !has_plan_updates)
            {
                break;
            }
        }

        if let Some(active_segment) = active_segment.take() {
            finalize_active_segment(
                active_segment,
                FinalizedReplayState {
                    plan: &mut plan,
                    base_replacement_history: &mut base_replacement_history,
                    rollout_suffix: &mut rollout_suffix,
                    discarded_history_effect_indexes: &mut discarded_history_effect_indexes,
                    previous_turn_settings: &mut previous_turn_settings,
                    reference_context_item: &mut reference_context_item,
                    world_state_replay: &mut world_state_replay,
                    window: &mut window,
                    pending_rollback_turns: &mut pending_rollback_turns,
                },
            );
        }

        let mut history = ContextManager::new();
        if let Some(checkpoint) = &base_replacement_history {
            history.replace(checkpoint.history.to_vec());
        }
        // Materialize exact history semantics from the replay-derived suffix. The eventual lazy
        // design should keep this same replay shape, but drive it from a resumable reverse source
        // instead of an eagerly loaded `&[RolloutItem]`.
        let rollout_suffix_start = rollout_items.len().saturating_sub(rollout_suffix.len());
        let mut additional_context_state = None;
        let mut repository_sources = None;
        let mut recovery_marker_retained = false;
        for (offset, item) in rollout_suffix.iter().enumerate() {
            let index = rollout_suffix_start + offset;
            if discarded_history_effect_indexes.contains(&index) {
                continue;
            }
            match item {
                RolloutItem::ReasoningGeneration(record) => {
                    if record.end == history.raw_items().len() {
                        history.note_reasoning_generation(record.clone());
                    }
                }
                RolloutItem::AdditionalContextState {
                    version,
                    state,
                    repository_sources: sources,
                    ..
                } => {
                    additional_context_state = (*version == 1).then_some(state);
                    if *version == 1
                        && let Some(sources) = sources
                    {
                        repository_sources = Some(sources.clone());
                    }
                }
                RolloutItem::ResponseItem(response_item) => {
                    if recovery_marker.as_ref().is_some_and(|(source, _)| *source == index) {
                        // Fill the resume-only marker after restoring the plan.
                        recovery_marker_retained = true;
                        continue;
                    }
                    // Durable plan state is replay metadata, not another model
                    // message or a second tool result.
                    if !crate::plan_store::PlanHistoryReplay::is_record(response_item)
                    {
                        history.record_items(std::iter::once(response_item), truncation_policy);
                    }
                }
                RolloutItem::InterAgentCommunicationMetadata { .. } => {}
                RolloutItem::Compacted(compacted) => {
                    history.replace(compacted.replacement_history.clone());
                }
                RolloutItem::EventMsg(_)
                | RolloutItem::TurnContext(_)
                | RolloutItem::SamplingBoundary(_)
                | RolloutItem::WorldState(_)
                | RolloutItem::ContextReplay { .. }
                | RolloutItem::SessionDiagnostics(_)
                | RolloutItem::ToolManifest(_)
                | RolloutItem::SessionMeta(_) => {}
            }
        }

        let reference_context_item = match reference_context_item {
            TurnReferenceContextItem::NeverSet | TurnReferenceContextItem::Cleared => None,
            TurnReferenceContextItem::Latest(turn_reference_context_item) => {
                Some(*turn_reference_context_item)
            }
        };

        // Segments and their contents were collected newest-first; replay the surviving records
        // chronologically so compaction resets and merge patches have their original meaning.
        // These are already rollback-filtered and newest-first. A full
        // snapshot or compaction resets the baseline; older patches/snapshots
        // cannot contribute and need not be decoded and merged only to discard.
        if let Some(reset) = world_state_replay.iter().position(|item| {
            matches!(item, RolloutItem::Compacted(_))
                || matches!(item, RolloutItem::WorldState(state) if state.full)
        }) {
            world_state_replay.truncate(reset + 1);
        }
        world_state_replay.reverse();
        let mut world_state_baseline: Option<WorldStateSnapshot> = None;
        for item in world_state_replay {
            match item {
                RolloutItem::Compacted(_) => world_state_baseline = None,
                RolloutItem::WorldState(world_state) if world_state.full => {
                    world_state_baseline = match serde_json::from_value(world_state.state.clone()) {
                        Ok(snapshot) => Some(snapshot),
                        Err(err) => {
                            tracing::warn!(%err, "failed to restore world-state snapshot");
                            None
                        }
                    };
                }
                RolloutItem::WorldState(world_state) => {
                    let Some(baseline) = world_state_baseline.as_mut() else {
                        tracing::warn!("ignored world-state patch without a full snapshot");
                        continue;
                    };
                    if let Err(err) = baseline.apply_merge_patch(&world_state.state) {
                        tracing::warn!(%err, "failed to apply world-state patch");
                        world_state_baseline = None;
                    }
                }
                RolloutItem::SessionMeta(_)
                | RolloutItem::ToolManifest(_)
                | RolloutItem::ContextReplay { .. }
                | RolloutItem::SessionDiagnostics(_)
                | RolloutItem::SamplingBoundary(_)
                | RolloutItem::ReasoningGeneration(_)
                | RolloutItem::ResponseItem(_)
                | RolloutItem::InterAgentCommunicationMetadata { .. }
                | RolloutItem::TurnContext(_)
                | RolloutItem::AdditionalContextState { .. }
                | RolloutItem::EventMsg(_) => {
                    unreachable!("only world-state replay items are collected")
                }
            }
        }

        let window = window.or(initial_window).unwrap_or(ReconstructedWindow {
            number: 0,
            first_id: None,
            previous_id: None,
            id: None,
        });
        let reasoning_generations = history.reasoning_generations();
        let mut history = history.into_raw_items();
        history.retain(|item| !codex_rollout::is_rollout_reconstruction_notice(item));
        let recovery_history_index = history.len();
        if let Some(notice) = reconstruction_notice {
            history.push(notice.clone());
        }
        // Reuse rollback ownership for the native plan stream. Compaction
        // replaces model history, not the raw owner ledger. A checkpoint copy
        // cannot donate a missing predecessor to this stream.
        let mut plan_lineage = None;
        let mut native_plan = crate::plan_store::PlanHistoryReplay::default();
        let mut latest_native_plan = None;
        let mut latest_owned_plan_event = None;
        if has_plan_history {
            for (index, item) in rollout_items.iter().enumerate() {
                if discarded_history_effect_indexes.contains(&index)
                    || review_plan_indexes.contains(&index)
                {
                    continue;
                }
                match item {
                    RolloutItem::ResponseItem(response)
                        if crate::plan_store::PlanHistoryReplay::is_record(response) =>
                    {
                        native_plan.observe(response);
                        latest_native_plan = Some(index);
                    }
                    RolloutItem::EventMsg(EventMsg::PlanUpdate(update)) => {
                        // Unlike tool outputs, these events are emitted while
                        // the publication gate still orders their revisions.
                        latest_owned_plan_event = Some((index, update));
                    }
                    _ => {}
                }
            }
        }
        let newer_unmatched_event = latest_native_plan.zip(latest_owned_plan_event)
            .filter(|(durable, (event, update))| event > durable && !native_plan.matches_plan_event(update));
        if let Some((selected, lineage)) = native_plan.finish() {
            if let Some((_, (_, update))) = newer_unmatched_event {
                plan = Some(update.clone());
                plan_lineage = Some(RestoredPlanLineage::with_gap(plan.as_ref(), None));
            } else if let Some(selected) = selected {
                plan = Some(selected);
                plan_lineage = Some(lineage);
            } else {
                // A malformed record cannot supply authority for the checklist.
                plan_lineage = Some(RestoredPlanLineage::with_gap(plan.as_ref(), None));
            }
        }
        if review_marker_gap || plan_lineage.as_ref().is_some_and(|lineage| !lineage.is_complete()) {
            history.push(ResponseItem::Message {
                id: Some(codex_protocol::ResponseItemId::new("msg_plan_reconstruction_gap")),
                role: "developer".into(),
                content: vec![codex_protocol::models::ContentItem::InputText {
                    text: "<plan_reconstruction_gap>Original plan scope could not be fully reconstructed from the surviving owner history. The restored checklist is not a complete original-requirement ledger. Recover the missing durable history before relying on checklist completion.</plan_reconstruction_gap>".into(),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            });
        }
        if recovery_marker_retained && let Some((_, marker)) = recovery_marker {
            crate::context::append_replayed_work(
                marker,
                &history[..recovery_history_index],
                plan.as_ref(),
            );
            history.insert(recovery_history_index, marker.clone());
        }
        let additional_context = additional_context_state
            .and_then(|state| crate::state::AdditionalContextStore::restore(state, &history))
            .unwrap_or_default();
        RolloutReconstruction {
            history,
            reasoning_generations,
            plan,
            plan_lineage,

            previous_turn_settings,
            reference_context_item,
            world_state_baseline,
            additional_context,
            repository_sources,
            window_number: window.number,
            first_window_id: window.first_id,
            previous_window_id: window.previous_id,
            window_id: window.id,
        }
    }
}

fn parse_uuid_v7(value: &str) -> Option<Uuid> {
    Uuid::parse_str(value)
        .ok()
        .filter(|uuid| uuid.get_version_num() == 7)
}

fn reconstructed_window_from_session_context_window(
    context_window: &SessionContextWindow,
) -> Option<ReconstructedWindow> {
    let id = parse_uuid_v7(&context_window.window_id)?;
    Some(ReconstructedWindow {
        number: 0,
        first_id: Some(id),
        previous_id: None,
        id: Some(id),
    })
}
