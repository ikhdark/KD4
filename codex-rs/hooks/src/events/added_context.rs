//! Owns collecting the context that hooks add for the model.

use std::collections::HashSet;

use codex_protocol::protocol::HookCompletedEvent;
use codex_protocol::protocol::HookOutputEntry;
use codex_protocol::protocol::HookOutputEntryKind;

use crate::engine::dispatcher;

#[derive(Debug, Default)]
pub struct ContextInjectingHookOutcome {
    pub hook_events: Vec<HookCompletedEvent>,
    pub should_stop: bool,
    pub stop_reason: Option<String>,
    pub additional_contexts: Vec<String>,
}

pub(in crate::events) struct ContextInjectingHandlerData {
    pub should_stop: bool,
    pub stop_reason: Option<String>,
    pub additional_contexts_for_model: Vec<String>,
}

impl ContextInjectingHookOutcome {
    pub(in crate::events) fn from_results(
        results: Vec<dispatcher::ParsedHandler<ContextInjectingHandlerData>>,
    ) -> Self {
        let should_stop = results.iter().any(|result| result.data.should_stop);
        let stop_reason = results
            .iter()
            .find_map(|result| result.data.stop_reason.clone());

        let mut additional_contexts = Vec::new();
        Self {
            hook_events: results
                .into_iter()
                .map(|result| {
                    additional_contexts.extend(result.data.additional_contexts_for_model);
                    result.completed
                })
                .collect(),
            should_stop,
            stop_reason,
            additional_contexts,
        }
    }

    pub(crate) fn from_serialization_failure(hook_events: Vec<HookCompletedEvent>) -> Self {
        Self {
            hook_events,
            ..Default::default()
        }
    }
}

pub(crate) fn join_text_chunks(chunks: Vec<String>) -> Option<String> {
    if chunks.is_empty() {
        None
    } else {
        Some(chunks.join("\n\n"))
    }
}

pub(crate) fn join_distinct_text_chunks<'a>(
    chunks: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    let mut seen = HashSet::new();
    let chunks: Vec<_> = chunks
        .into_iter()
        .map(str::trim)
        .filter(|chunk| seen.insert(*chunk))
        .collect();
    (!chunks.is_empty()).then(|| chunks.join("\n\n"))
}

pub(crate) fn append_additional_context(
    entries: &mut Vec<HookOutputEntry>,
    additional_contexts_for_model: &mut Vec<String>,
    additional_context: String,
) {
    entries.push(HookOutputEntry {
        kind: HookOutputEntryKind::Context,
        text: additional_context.clone(),
    });
    additional_contexts_for_model.push(additional_context);
}
