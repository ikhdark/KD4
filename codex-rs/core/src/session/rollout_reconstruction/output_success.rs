//! Owns which replayed Code Mode outputs were successful.
//!
//! The success mark is not part of the saved output: the provider never sees it.
//! The prompt shortens repeated output only when it is set, so a restart without
//! it would send those outputs in another form than the provider already holds.
//! The host's record of the finished cell proves it instead.

use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::HashSet;

use codex_protocol::items::DynamicToolCallItem;
use codex_protocol::items::DynamicToolCallStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use codex_code_mode::SCRIPT_RUNNING;

use crate::tools::code_mode::PUBLIC_TOOL_NAME;
use crate::tools::code_mode::SCRIPT_COMPLETED;
use crate::tools::code_mode::WAIT_TOOL_NAME;
use crate::tools::code_mode::is_code_mode_cell_item;

/// Which finished cell answers a call.
enum Cell {
    /// `exec`: the cell it started.
    StartedByCall,
    /// `wait`: the cell it names.
    Named(String),
}

/// `None` once a second record uses the same identity.
type Records<'a, T> = HashMap<&'a str, Option<T>>;

pub(super) struct SuccessfulOutputs<'a>(HashSet<&'a str>);

impl<'a> SuccessfulOutputs<'a> {
    pub(super) fn scan(items: &'a [RolloutItem]) -> Self {
        let mut calls: Records<'_, (usize, Cell)> = HashMap::new();
        let mut finished_by_call: Records<'_, (usize, bool)> = HashMap::new();
        let mut finished_by_cell: Records<'_, (usize, bool)> = HashMap::new();
        let mut outputs: HashMap<&str, bool> = HashMap::new();
        for (index, item) in items.iter().enumerate() {
            match item {
                RolloutItem::ResponseItem(ResponseItem::CustomToolCall { name, namespace, call_id, .. })
                    if name == PUBLIC_TOOL_NAME && has_no_namespace(namespace) =>
                {
                    insert_unique(&mut calls, call_id, (index, Cell::StartedByCall));
                }
                RolloutItem::ResponseItem(ResponseItem::FunctionCall { name, namespace, call_id, arguments, .. })
                    if name == WAIT_TOOL_NAME && has_no_namespace(namespace) =>
                {
                    let cell_id = serde_json::from_str::<serde_json::Value>(arguments).ok()
                        .and_then(|arguments| arguments["cell_id"].as_str().map(str::to_owned));
                    if let Some(cell_id) = cell_id {
                        insert_unique(&mut calls, call_id, (index, Cell::Named(cell_id)));
                    }
                }
                RolloutItem::EventMsg(EventMsg::ItemCompleted(event)) => {
                    if let TurnItem::DynamicToolCall(cell) = &event.item
                        && is_code_mode_cell_item(cell)
                    {
                        let finished = (index, is_successful(cell));
                        if let Some(call_id) = cell.arguments["call_id"].as_str() {
                            insert_unique(&mut finished_by_call, call_id, finished);
                        }
                        if let Some(cell_id) = cell.arguments["cell_id"].as_str() {
                            insert_unique(&mut finished_by_cell, cell_id, finished);
                        }
                    }
                }
                RolloutItem::ResponseItem(
                    ResponseItem::CustomToolCallOutput { call_id, output, .. }
                    | ResponseItem::FunctionCallOutput { call_id, output, .. },
                ) => {
                    // Only a cell that finished between the call and this output
                    // proves it. One that finishes later belongs to a later wait.
                    let finished_successfully = calls.get(call_id.as_str())
                        .and_then(Option::as_ref)
                        .is_some_and(|(called, cell)| {
                            let finished = match cell {
                                Cell::StartedByCall => finished_by_call.get(call_id.as_str()),
                                Cell::Named(cell_id) => finished_by_cell.get(cell_id.as_str()),
                            };
                            finished.copied().flatten()
                                .is_some_and(|(finished, successful)| successful && *called < finished)
                        });
                    outputs.entry(call_id)
                        .and_modify(|successful| *successful = false)
                        .or_insert(match status_line(output) {
                            Some(StatusLine::Running) => true,
                            Some(StatusLine::Completed) => false,
                            None => finished_successfully,
                        });
                }
                _ => {}
            }
        }
        // A call ID that was used again proves neither of its results.
        outputs.retain(|call_id, successful| {
            *successful && calls.get(call_id).is_some_and(Option::is_some)
        });
        Self(outputs.into_keys().collect())
    }

    /// Sets the mark on a proven output. Everything else stays as it was saved.
    pub(super) fn mark<'i>(&self, item: Cow<'i, ResponseItem>) -> Cow<'i, ResponseItem> {
        let proven = match item.as_ref() {
            ResponseItem::CustomToolCallOutput { call_id, output, .. }
            | ResponseItem::FunctionCallOutput { call_id, output, .. } => {
                output.success.is_none() && self.0.contains(call_id.as_str())
            }
            _ => false,
        };
        if !proven {
            return item;
        }
        let mut item = item.into_owned();
        if let ResponseItem::CustomToolCallOutput { output, .. }
        | ResponseItem::FunctionCallOutput { output, .. } = &mut item
        {
            output.success = Some(true);
        }
        Cow::Owned(item)
    }
}

fn insert_unique<'a, T>(records: &mut Records<'a, T>, key: &'a str, value: T) {
    records.entry(key).and_modify(|known| *known = None).or_insert(Some(value));
}

fn has_no_namespace(namespace: &Option<String>) -> bool {
    namespace.as_deref().is_none_or(str::is_empty)
}

fn is_successful(cell: &DynamicToolCallItem) -> bool {
    cell.status == DynamicToolCallStatus::Completed && cell.success == Some(true)
}

/// The host's own line at the top of some outputs.
enum StatusLine {
    /// The cell went on. What it had printed so far was delivered as a success.
    Running,
    /// A script can finish although a tool call it required failed. Only then does
    /// the output of a completed cell open with its status.
    Completed,
}

fn status_line(output: &FunctionCallOutputPayload) -> Option<StatusLine> {
    let text = output.body.joined_text()?;
    if text.starts_with(SCRIPT_RUNNING) {
        Some(StatusLine::Running)
    } else {
        text.starts_with(SCRIPT_COMPLETED).then_some(StatusLine::Completed)
    }
}
