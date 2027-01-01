//! Tells a compacted context which values its Code Mode store holds.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use codex_code_mode::StoredKeys;
use codex_protocol::models::ResponseItem;

use crate::session::session::Session;

const STORED_KEYS: &str = "Your Code Mode store holds these values. load(key) gets one:";

/// The store at the end of the newest cell that reported it.
#[derive(Default)]
struct LastSeen(Mutex<Arc<StoredKeys>>);

pub(crate) fn remember(sess: &Session, keys: &StoredKeys) {
    let seen = sess.services.session_extension_data.get_or_init(LastSeen::default);
    *seen.0.lock().unwrap_or_else(PoisonError::into_inner) = Arc::new(keys.clone());
}

/// The next compaction lists the store anew.
pub(super) fn is_context_text(text: &str) -> bool {
    text.starts_with(STORED_KEYS)
}

pub(super) fn context(sess: &Session) -> Option<ResponseItem> {
    let seen = sess.services.session_extension_data.get::<LastSeen>()?;
    let keys = Arc::clone(&seen.0.lock().unwrap_or_else(PoisonError::into_inner));
    if keys.total == 0 {
        return None;
    }
    // Names are the script's own text, so quote them.
    let rows = keys.newest.iter()
        .map(|entry| format!("{} ({} bytes)", serde_json::json!(entry.key), entry.bytes))
        .collect::<Vec<_>>().join(", ");
    let more = match keys.total - keys.newest.len() {
        0 => String::new(),
        more => format!(" and {more} more in listKeys()"),
    };
    Some(super::compaction_context_message(format!("{STORED_KEYS} {rows}{more}.")))
}