//! Owns the commit of a completed cell.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use crate::runtime::StoredValue;
use crate::session_runtime::CellEvent;
use crate::session_runtime::OutputItem;
use crate::session_runtime::materialize_terminal_parts;
use crate::session_runtime::output_items_resident_bytes;
use crate::session_runtime::with_terminal_copy_budget;

use super::lifecycle::CellHost;
use super::lifecycle::CellState;
use super::lifecycle::CompletionCommit;
use super::lifecycle::prepend_initial_yield;

pub(super) struct RuntimeCompletion {
    pub(super) writes: HashMap<String, StoredValue>,
    pub(super) error_text: Option<String>,
    pub(super) output_loss: Option<codex_code_mode_protocol::OutputLoss>,
}

pub(super) enum FinalizationStep {
    CallbacksDrained(RuntimeCompletion),
    Committed(Option<CellEvent>),
}

pub(super) type Finalization = std::pin::Pin<Box<dyn Future<Output = FinalizationStep> + Send>>;

/// Takes the output now; the returned future commits it with the stored writes.
pub(super) fn commit_completed_cell<H: CellHost>(
    host: Arc<H>,
    cell_state: Arc<CellState>,
    completion: RuntimeCompletion,
    content_items: &mut Vec<OutputItem>,
    pending_explicit_yield: Option<(usize, usize)>,
) -> Finalization {
    let pending_yield_items = pending_explicit_yield.map(|(item_count, _)| {
        let later_items = content_items.split_off(item_count);
        std::mem::replace(content_items, later_items)
    });
    let event = CellEvent::Completed {
        content_items: std::mem::take(content_items),
        error_text: completion.error_text,
        output_loss: completion.output_loss,
    };
    Box::pin(async move {
        let (pending_yield, commit_yield) = match pending_yield_items {
            Some(items) => {
                let bytes = output_items_resident_bytes(&items);
                with_terminal_copy_budget(bytes, move || {
                    let copy = items.clone();
                    (Some(items), Some(copy))
                }).await
            }
            None => (None, None),
        };
        let rejected = match host.commit_completion(
            completion.writes,
            event,
            commit_yield,
            cell_state,
        ).await {
            CompletionCommit::Committed => None,
            CompletionCommit::Rejected(event) => {
                let (event, pending_yield) =
                    materialize_terminal_parts(event, pending_yield.map(Arc::new)).await;
                Some(prepend_initial_yield(event, pending_yield))
            }
        };
        FinalizationStep::Committed(rejected)
    })
}

pub(super) fn rejected_completion_content(event: Option<CellEvent>) -> Vec<OutputItem> {
    match event {
        Some(CellEvent::Completed { content_items, .. }) => content_items,
        None => Vec::new(),
        Some(event) => panic!("completion commit rejected an unexpected event: {event:?}"),
    }
}
