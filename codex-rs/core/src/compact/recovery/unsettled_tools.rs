//! Owns the redacted inventory of tool outcomes unknown at hot compaction.

use codex_protocol::ResponseItemId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;

use crate::stable_context::UNSETTLED_TOOLS_ITEM_ID_BASE;

const UNSETTLED_TOOLS_INSTRUCTION: &str =
    "Missing or ambiguous results do not establish execution, success or rollback. Check retained evidence and actual state before considering retry.";
const UNSETTLED_TOOLS_RECOVERY_INSTRUCTION: &str =
    "Use read_tool_output with recovery for the exact redacted inventory, not for proof of an outcome. Never use a truncated call_id for lookup.";
const PREVIEW_OPERATIONS: usize = 8;
const PREVIEW_CALL_ID_CHARS: usize = 240;
pub(super) const UNSETTLED_TOOLS_ARCHIVE_FIELD: &str = "unsettled_tools";

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum UnknownOutcomeSource {
    UnpairedCall,
    UnpairedOutput,
    MissingResponse,
}

#[derive(Serialize)]
struct UnsettledToolOperation<'a> {
    call_id: &'a str,
    source: UnknownOutcomeSource,
}

pub(super) struct UnsettledTools<'a> {
    operations: Vec<UnsettledToolOperation<'a>>,
}

impl<'a> UnsettledTools<'a> {
    // Projection normalizes away orphan outputs, and an opaque checkpoint
    // need not mention missing results. Use the untrimmed source window.
    pub(super) fn collect(items: &'a [ResponseItem]) -> Self {
        let pairs = crate::tool_occurrence::pairs(items);
        let operations = items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                let (_, is_call, call_id) = crate::tool_occurrence::identity(item)?;
                if matches!(item, ResponseItem::ToolSearchCall { execution, .. }
                    | ResponseItem::ToolSearchOutput { execution, .. } if execution == "server")
                {
                    return None;
                }
                let source = match (is_call, pairs[index]) {
                    (true, None) => UnknownOutcomeSource::UnpairedCall,
                    (false, None) => UnknownOutcomeSource::UnpairedOutput,
                    (false, Some(_))
                        if crate::tool_history::is_unavailable_tool_result(item, items.get(index + 1)) =>
                    {
                        UnknownOutcomeSource::MissingResponse
                    }
                    (_, Some(_)) => return None,
                };
                Some(UnsettledToolOperation { call_id, source })
            })
            .collect();
        Self { operations }
    }

    pub(super) fn archive(&self) -> Option<Value> {
        // A preview can omit an occurrence or truncate its only identifier.
        // In either case archive the same population in the same order.
        let lossy = self.operations.len() > PREVIEW_OPERATIONS
            || self.operations.iter().any(|operation| {
                operation.call_id.len() > PREVIEW_CALL_ID_CHARS
                    && operation.call_id.chars().nth(PREVIEW_CALL_ID_CHARS).is_some()
            });
        lossy.then(|| self.inventory(&self.operations, None))
    }

    pub(super) fn notice(&self, artifact_id: Option<&str>) -> Option<ResponseItem> {
        if self.operations.is_empty() {
            return None;
        }
        let operations = self
            .operations
            .iter()
            .take(PREVIEW_OPERATIONS)
            .map(|operation| {
                json!({
                    "call_id": operation.call_id.chars().take(PREVIEW_CALL_ID_CHARS).collect::<String>(),
                    "call_id_truncated": operation.call_id.chars().nth(PREVIEW_CALL_ID_CHARS).is_some(),
                    "source": operation.source,
                })
            })
            .collect::<Vec<_>>();
        let omitted_count = self.operations.len() - operations.len();
        let mut notice = self.inventory(&operations, Some(omitted_count));
        notice["instruction"] = UNSETTLED_TOOLS_INSTRUCTION.into();
        if let Some(artifact_id) = artifact_id {
            notice["recovery"] = json!({
                "artifact_id": artifact_id,
                "selectors": [{
                    "kind": "json_pointer",
                    "pointer": format!("/{UNSETTLED_TOOLS_ARCHIVE_FIELD}"),
                }],
            });
            notice["recovery_instruction"] = UNSETTLED_TOOLS_RECOVERY_INSTRUCTION.into();
        }
        Some(ResponseItem::Message {
            id: Some(ResponseItemId::new(UNSETTLED_TOOLS_ITEM_ID_BASE)),
            role: "developer".into(),
            content: vec![ContentItem::InputText { text: notice.to_string() }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        })
    }

    fn inventory(&self, operations: impl Serialize, omitted_count: Option<usize>) -> Value {
        let mut value = json!({
            "kind": "compaction_unsettled_tools",
            "outcome_unknown": true,
            "retry_safe": false,
            "unresolved_count": self.operations.len(),
        });
        // The model reads the counts before the list, so the list goes in last.
        if let Some(omitted_count) = omitted_count {
            value["omitted_count"] = omitted_count.into();
        }
        value["operations"] = json!(operations);
        value
    }
}
