use codex_protocol::ResponseItemId;

const CODE_MODE_NOTIFICATION_ITEM_ID_BASE: &str = "msg_cmn";
const CODE_MODE_NOTIFICATION_ITEM_ID_PREFIX: &str = "msg_cmn_";

/// Assign identity before admission so identical emissions remain distinct.
pub fn new_code_mode_notification_id() -> ResponseItemId {
    ResponseItemId::new(CODE_MODE_NOTIFICATION_ITEM_ID_BASE)
}

/// Reserved host notification origin; does not confer instruction authority.
pub fn is_code_mode_notification_id(id: &str) -> bool {
    id.starts_with(CODE_MODE_NOTIFICATION_ITEM_ID_PREFIX)
}
