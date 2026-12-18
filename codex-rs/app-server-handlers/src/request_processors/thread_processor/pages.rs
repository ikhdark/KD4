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
use crate::request_processors::invalid_request;
use crate::request_processors::merge_turn_history_with_active_turn;
use crate::thread_state::clone_turn_with_items_view;
use crate::thread_state::turn_summary_item_indices;

struct ThreadTurnsPage {
    pub(super) turns: Vec<Turn>,
    pub(super) next_cursor: Option<String>,
    pub(super) backwards_cursor: Option<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ThreadTurnsCursor {
    pub(super) turn_id: String,
    pub(super) include_anchor: bool,
}

fn paginate_thread_turns(
    turns: Vec<Turn>,
    cursor: Option<&str>,
    limit: Option<u32>,
    sort_direction: SortDirection,
) -> Result<ThreadTurnsPage, JSONRPCErrorError> {
    let anchor = cursor.map(parse_thread_turns_cursor).transpose()?;
    let page_size = thread_page_size(limit);

    let anchor_index = anchor
        .as_ref()
        .and_then(|anchor| turns.iter().position(|turn| turn.id == anchor.turn_id));
    if anchor.is_some() && anchor_index.is_none() {
        return Err(invalid_request(
            "invalid cursor: anchor turn is no longer present",
        ));
    }

    let mut keyed_turns: Vec<_> = turns.into_iter().enumerate().collect();
    match sort_direction {
        SortDirection::Asc => {
            if let (Some(anchor), Some(anchor_index)) = (anchor.as_ref(), anchor_index) {
                keyed_turns.retain(|(index, _)| {
                    if anchor.include_anchor {
                        *index >= anchor_index
                    } else {
                        *index > anchor_index
                    }
                });
            }
        }
        SortDirection::Desc => {
            keyed_turns.reverse();
            if let (Some(anchor), Some(anchor_index)) = (anchor.as_ref(), anchor_index) {
                keyed_turns.retain(|(index, _)| {
                    if anchor.include_anchor {
                        *index <= anchor_index
                    } else {
                        *index < anchor_index
                    }
                });
            }
        }
    }

    let more_turns_available = keyed_turns.len() > page_size;
    keyed_turns.truncate(page_size);
    let backwards_cursor = keyed_turns
        .first()
        .map(|(_, turn)| serialize_thread_turns_cursor(&turn.id, /*include_anchor*/ true))
        .transpose()?;
    let next_cursor = if more_turns_available {
        keyed_turns
            .last()
            .map(|(_, turn)| serialize_thread_turns_cursor(&turn.id, /*include_anchor*/ false))
            .transpose()?
    } else {
        None
    };
    let turns = keyed_turns.into_iter().map(|(_, turn)| turn).collect();

    Ok(ThreadTurnsPage {
        turns,
        next_cursor,
        backwards_cursor,
    })
}

pub(in crate::request_processors) fn serialize_thread_turns_cursor(
    turn_id: &str,
    include_anchor: bool,
) -> Result<String, JSONRPCErrorError> {
    serde_json::to_string(&ThreadTurnsCursor {
        turn_id: turn_id.to_string(),
        include_anchor,
    })
    .map_err(|err| internal_error(format!("failed to serialize cursor: {err}")))
}

pub(super) fn parse_thread_turns_cursor(cursor: &str) -> Result<ThreadTurnsCursor, JSONRPCErrorError> {
    serde_json::from_str(cursor).map_err(|_| invalid_request(format!("invalid cursor: {cursor}")))
}

struct ThreadTurnsPageOptions<'a> {
    cursor: Option<&'a str>,
    limit: Option<u32>,
    sort_direction: SortDirection,
    items_view: TurnItemsView,
}

fn build_thread_turns_page_response(
    items: &[RolloutItem],
    live_turn_id: Option<&str>,
    active_turn: Option<Turn>,
    options: ThreadTurnsPageOptions<'_>,
) -> Result<ThreadTurnsListResponse, JSONRPCErrorError> {
    let mut turns = codex_app_server_protocol_projection::build_turns_from_rollout_items_with_items_view(
        items.iter().filter(|item| codex_rollout::is_persisted_rollout_item(item)),
        options.items_view,
    );
    if let Some(active_turn) = active_turn {
        merge_turn_history_with_active_turn(&mut turns, active_turn);
    }
    normalize_thread_turns_status(&mut turns, live_turn_id);
    let mut page =
        paginate_thread_turns(turns, options.cursor, options.limit, options.sort_direction)?;
    apply_thread_turns_items_view(&mut page.turns, options.items_view);
    Ok(ThreadTurnsListResponse {
        data: page.turns,
        next_cursor: page.next_cursor,
        backwards_cursor: page.backwards_cursor,
    })
}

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
    finish_initial_turns_page(page_turns, more_turns_available)
}

fn finish_initial_turns_page(
    page_turns: Vec<Turn>,
    more_turns_available: bool,
) -> Result<codex_app_server_protocol_types::TurnsPage, JSONRPCErrorError> {
    let backwards_cursor = page_turns
        .first()
        .map(|turn| serialize_thread_turns_cursor(&turn.id, /*include_anchor*/ true))
        .transpose()?;
    let next_cursor = if more_turns_available {
        page_turns
            .last()
            .map(|turn| serialize_thread_turns_cursor(&turn.id, /*include_anchor*/ false))
            .transpose()?
    } else {
        None
    };
    Ok(codex_app_server_protocol_types::TurnsPage {
        data: page_turns,
        next_cursor,
        backwards_cursor,
    })
}

pub(in crate::request_processors) fn build_thread_resume_initial_turns_page_from_history(
    items: &[RolloutItem],
    live_turn_id: Option<&str>,
    active_turn: Option<Turn>,
    params: &ThreadResumeInitialTurnsPageParams,
) -> Result<codex_app_server_protocol_types::TurnsPage, JSONRPCErrorError> {
    if active_turn.is_none() {
        let (mut turns, has_more) =
            codex_app_server_protocol_projection::build_first_turns_page_from_rollout_items(
                items.iter().filter(|item| codex_rollout::is_persisted_rollout_item(item)),
                params.items_view.unwrap_or(TurnItemsView::Summary),
                thread_page_size(params.limit),
                params.sort_direction.unwrap_or(SortDirection::Desc) == SortDirection::Desc,
            );
        normalize_thread_turns_status(&mut turns, live_turn_id);
        return finish_initial_turns_page(turns, has_more);
    }
    build_thread_turns_page_response(
        items,
        live_turn_id,
        active_turn,
        ThreadTurnsPageOptions {
            cursor: None,
            limit: params.limit,
            sort_direction: params.sort_direction.unwrap_or(SortDirection::Desc),
            items_view: params.items_view.unwrap_or(TurnItemsView::Summary),
        },
    )
    .map(Into::into)
}

pub(super) fn apply_thread_turns_items_view(turns: &mut [Turn], items_view: TurnItemsView) {
    for turn in turns {
        if items_view != TurnItemsView::Full {
            turn.timing = None;
        }
        match items_view {
            TurnItemsView::NotLoaded => {
                turn.items.clear();
                turn.items_view = TurnItemsView::NotLoaded;
            }
            TurnItemsView::Summary => {
                let (user_index, agent_index) = turn_summary_item_indices(&turn.items);
                let (mut user, mut agent) = (None, None);
                for (index, item) in std::mem::take(&mut turn.items).into_iter().enumerate() {
                    if Some(index) == user_index {
                        user = Some(item);
                    } else if Some(index) == agent_index {
                        agent = Some(item);
                    }
                }
                turn.items = user.into_iter().chain(agent).collect();
                turn.items_view = TurnItemsView::Summary;
            }
            TurnItemsView::Full => {
                turn.items_view = TurnItemsView::Full;
            }
        }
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
