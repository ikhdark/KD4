//! Owns which delivery exemption a tool output inherits from its call.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Weak;

use codex_protocol::models::ResponseItem;

use crate::context_manager::history::weak_ptr_eq_arc;

/// Occurrence-aware tool ownership without repeated history scans.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ToolCallClassification {
    pub(super) exact_read: bool,
    pub(super) code_mode_budget: bool,
}

#[derive(Clone, Debug, Default)]
pub(in crate::context_manager::history) struct ToolCallClassificationIndex {
    pub(super) source: Weak<Vec<ResponseItem>>,
    // Function (including legacy shell) and custom occurrences are independent.
    // Ambiguous owners cannot confer exemptions, but still protect exact claims.
    pending: [HashMap<String, ToolCallClassification>; 2],
}

impl ToolCallClassificationIndex {
    pub(super) fn refresh(&mut self, items: &Arc<Vec<ResponseItem>>) {
        if !weak_ptr_eq_arc(&self.source, items) {
            self.pending = Default::default();
            for item in items.iter() {
                self.observe(item);
            }
            self.source = Arc::downgrade(items);
        }
    }

    pub(super) fn observe(&mut self, item: &ResponseItem) -> ToolCallClassification {
        let Some((kind, is_call, id)) = crate::tool_occurrence::history_identity(item) else {
            return ToolCallClassification::default();
        };
        let Some(pending) = self.pending.get_mut(usize::from(kind)) else {
            return ToolCallClassification::default();
        };
        if !is_call {
            return pending.remove(id).unwrap_or_default();
        }
        let class = match item {
            ResponseItem::FunctionCall { name, namespace: None, .. }
            | ResponseItem::CustomToolCall { name, namespace: None, .. } => ToolCallClassification {
                exact_read: matches!(name.as_str(), "read_file" | "read_tool_output"),
                code_mode_budget: matches!(name.as_str(), "exec" | "wait"),
            },
            _ => ToolCallClassification::default(),
        };
        pending.entry(id.to_owned()).and_modify(|old| {
            old.code_mode_budget = false;
            old.exact_read |= class.exact_read;
        }).or_insert(class);
        ToolCallClassification::default()
    }

    // Workspace-evidence preparation is a preview; only recording consumes
    // the occurrence, so recording the same item observes the same budget.
    pub(super) fn output_class(&self, item: &ResponseItem) -> ToolCallClassification {
        let Some((kind, false, id)) = crate::tool_occurrence::history_identity(item) else {
            return ToolCallClassification::default();
        };
        self.pending.get(usize::from(kind))
            .and_then(|pending| pending.get(id))
            .copied()
            .unwrap_or_default()
    }
}
