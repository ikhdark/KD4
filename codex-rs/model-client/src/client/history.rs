//! Which history of the previous request the provider still holds, and what goes on the wire.

mod incremental;
mod wire_equality;

use super::ModelClient;
pub(crate) use wire_equality::omit_response_item_id_from_wire;
pub(crate) use wire_equality::websocket_history_items_match;
pub(super) use wire_equality::ordered_json_values_match;
use wire_equality::clear_tool_search_count;
use wire_equality::omit_tool_search_count_from_wire;
use wire_equality::responses_request_properties_match;

impl ModelClient {
    pub(super) fn prepare_response_items_for_request(&self, input: &mut codex_api::ResponsesInput) {
        // Durable history keeps IDs that the provider would refuse.
        input.rewrite_items(|item| {
            let omit_id = omit_response_item_id_from_wire(item);
            if !omit_id && !omit_tool_search_count_from_wire(item) {
                return None;
            }
            let mut rewritten = item.clone();
            if omit_id {
                rewritten.set_id(/*new_id*/ None);
            }
            clear_tool_search_count(&mut rewritten);
            Some(rewritten)
        });
    }
}
