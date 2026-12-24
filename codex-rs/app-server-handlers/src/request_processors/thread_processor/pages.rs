use super::thread_page_size;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::RolloutItem;
use crate::request_processors::SortDirection;
use crate::request_processors::ThreadResumeInitialTurnsPageParams;
use crate::request_processors::ThreadTurnsListResponse;
use crate::request_processors::Turn;
use crate::request_processors::TurnItemsView;
use crate::request_processors::TurnStatus;
use crate::request_processors::internal_error;
use crate::thread_state::IndexedTurnPage;
use crate::thread_state::clone_turn_with_items_view;
use codex_app_server_protocol_projection::turn_summary_item_indices;
use codex_thread_store::HistoryPageCursors;

pub(in crate::request_processors) fn omit_initial_turn_timing(
    mut page: codex_app_server_protocol_types::TurnsPage,
) -> codex_app_server_protocol_types::TurnsPage {
    // The resume preview is for opening history, not transferring potentially
    // multi-megabyte diagnostic evidence. Explicit full turn reads retain it.
    for turn in &mut page.data {
        turn.timing = None;
    }
    page
}

pub(in crate::request_processors) fn build_thread_resume_initial_turns_page(
    turns: &[Turn],
    params: &ThreadResumeInitialTurnsPageParams,
) -> Result<codex_app_server_protocol_types::TurnsPage, JSONRPCErrorError> {
    let mut ids = std::collections::HashSet::with_capacity(turns.len());
    if turns.iter().any(|turn| !ids.insert(&turn.id)) {
        return Err(internal_error(
            codex_app_server_protocol_projection::ambiguous_turn_id_error().to_string(),
        ));
    }
    let page_size = thread_page_size(params.limit);
    let sort_direction = params.sort_direction.unwrap_or(SortDirection::Desc);
    let more_turns_available = turns.len() > page_size;
    let items_view = params.items_view.unwrap_or(TurnItemsView::Summary);
    let page_turns = match sort_direction {
        SortDirection::Asc => turns
            .iter()
            .take(page_size)
            .map(|turn| clone_turn_with_items_view(turn, items_view))
            .collect::<Vec<_>>(),
        SortDirection::Desc => turns
            .iter()
            .rev()
            .take(page_size)
            .map(|turn| clone_turn_with_items_view(turn, items_view))
            .collect::<Vec<_>>(),
    };
    finish_turns_page(page_turns, more_turns_available).map(Into::into)
}

pub(in crate::request_processors) fn finish_indexed_turns_page(
    mut page: IndexedTurnPage,
    live_turn_id: Option<&str>,
) -> Result<ThreadTurnsListResponse, JSONRPCErrorError> {
    normalize_thread_turns_status(&mut page.turns, live_turn_id);
    finish_turns_page(page.turns, page.more_turns_available)
}

fn finish_turns_page(
    turns: Vec<Turn>,
    has_more: bool,
) -> Result<ThreadTurnsListResponse, JSONRPCErrorError> {
    let cursors = HistoryPageCursors::turns(&turns, has_more, |turn| &turn.id)
        .map_err(|err| internal_error(format!("failed to serialize cursor: {err}")))?;
    Ok(ThreadTurnsListResponse {
        data: turns,
        next_cursor: cursors.next_cursor,
        backwards_cursor: cursors.backwards_cursor,
    })
}

pub(super) fn build_thread_resume_initial_turns_page_from_history(
    items: &[RolloutItem],
    params: &ThreadResumeInitialTurnsPageParams,
) -> Result<codex_app_server_protocol_types::TurnsPage, JSONRPCErrorError> {
    let (turns, has_more) =
        codex_app_server_protocol_projection::build_first_turns_page_from_rollout_items(
            items.iter().filter(|item| codex_rollout::is_persisted_rollout_item(item)),
            params.items_view.unwrap_or(TurnItemsView::Summary),
            thread_page_size(params.limit),
            params.sort_direction.unwrap_or(SortDirection::Desc) == SortDirection::Desc,
        )
        .map_err(|error| internal_error(error.to_string()))?;
    // The cold resume owner normalizes all prepared pages before publication.
    finish_turns_page(turns, has_more).map(Into::into)
}

pub(super) fn apply_thread_turns_items_view(turns: &mut [Turn], items_view: TurnItemsView) {
    for turn in turns {
        if items_view != TurnItemsView::Full {
            turn.timing = None;
        }
        match items_view {
            TurnItemsView::NotLoaded => {
                turn.items.clear();
            }
            TurnItemsView::Summary => {
                let (user_index, agent_index) = turn_summary_item_indices(&turn.items, |item| item);
                let (mut user, mut agent) = (None, None);
                for (index, item) in std::mem::take(&mut turn.items).into_iter().enumerate() {
                    if Some(index) == user_index {
                        user = Some(item);
                    } else if Some(index) == agent_index {
                        agent = Some(item);
                    }
                }
                turn.items = user.into_iter().chain(agent).collect();
            }
            TurnItemsView::Full => {}
        }
        turn.items_view = items_view;
    }
}


pub(crate) fn normalize_thread_turns_status(
    turns: &mut [Turn],
    live_turn_id: Option<&str>,
) {
    for turn in turns {
        if matches!(turn.status, TurnStatus::InProgress) && Some(turn.id.as_str()) != live_turn_id {
            turn.status = TurnStatus::Interrupted;
        }
    }
}
