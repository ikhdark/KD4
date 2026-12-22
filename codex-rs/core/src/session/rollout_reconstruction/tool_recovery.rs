use super::*;

/// Recovery is derived from the existing durable invocation/result stream, not
/// handler-return notifications. A crash after effects but before result append
/// therefore leaves an unresolved invocation visible on resume.
pub(in crate::session) fn append_unsettled_tool_recovery(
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

pub(in crate::session) fn unsettled_tool_recovery_page(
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
pub(in crate::session) fn recovery_item_turn(item: &RolloutItem) -> Option<&str> {
    match item {
        RolloutItem::TurnContext(context) => context.turn_id.as_deref(),
        RolloutItem::SamplingBoundary(boundary) => boundary.turn_id.as_deref(),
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
                if crate::tools::registry::is_model_delivery_unavailable_receipt(item, &call_id))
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
            } if execution == codex_protocol::models::CLIENT_TOOL_EXECUTION => (RecoveryCallKind::ClientSearch, call_id, true, None),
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
            } if execution == codex_protocol::models::CLIENT_TOOL_EXECUTION => (RecoveryCallKind::ClientSearch, call_id, false, None),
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
                text == crate::tools::registry::UNAVAILABLE_MODEL_PROJECTION)
        {
            // Only the next typed item can be an adjacent host receipt. The
            // active-turn cutoff and EOF finish with no following item.
            self.previous_result = Some((source, call_id));
        }
    }

    pub(in crate::session) fn into_entries(mut self) -> impl ExactSizeIterator<Item = serde_json::Value> {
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

pub(in crate::session) fn unsettled_tool_recovery_entries(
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
