use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;

/// JSON anchors shared by the local projection and reconstructed history.
/// Other stores may issue opaque cursors of their own.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryTurnCursor {
    pub turn_id: String,
    pub include_anchor: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryItemCursor {
    pub turn_id: String,
    pub item_id: String,
    pub include_anchor: bool,
}

pub fn parse_history_cursor<C: DeserializeOwned>(cursor: Option<&str>) -> Result<Option<C>, String> {
    cursor
        .map(|raw| serde_json::from_str(raw).map_err(|_| format!("invalid cursor: {raw}")))
        .transpose()
}

pub struct HistoryPageCursors {
    pub next_cursor: Option<String>,
    pub backwards_cursor: Option<String>,
}

impl HistoryPageCursors {
    pub fn turns<T>(
        turns: &[T],
        has_more: bool,
        turn_id: impl Fn(&T) -> &str,
    ) -> serde_json::Result<Self> {
        Self::encode(turns, has_more, |turn, include_anchor| HistoryTurnCursor {
            turn_id: turn_id(turn).to_owned(),
            include_anchor,
        })
    }

    pub fn items<T>(
        items: &[T],
        has_more: bool,
        ids: impl Fn(&T) -> (&str, &str),
    ) -> serde_json::Result<Self> {
        Self::encode(items, has_more, |item, include_anchor| {
            let (turn_id, item_id) = ids(item);
            HistoryItemCursor {
                turn_id: turn_id.to_owned(),
                item_id: item_id.to_owned(),
                include_anchor,
            }
        })
    }

    fn encode<T, C: Serialize>(
        page: &[T],
        has_more: bool,
        anchor: impl Fn(&T, bool) -> C,
    ) -> serde_json::Result<Self> {
        // Reversing direction includes the first entry to catch updates.
        // Continuing in the same direction resumes after the last entry.
        let backwards_cursor = page
            .first()
            .map(|entry| serde_json::to_string(&anchor(entry, true)))
            .transpose()?;
        let next_cursor = page
            .last()
            .filter(|_| has_more)
            .map(|entry| serde_json::to_string(&anchor(entry, false)))
            .transpose()?;
        Ok(Self {
            next_cursor,
            backwards_cursor,
        })
    }
}

/// Ordered candidates for a turn or item page, before filtering and limiting.
///
/// `include_anchor` is present exactly when a cursor was supplied. A supplied
/// cursor whose index could not be resolved is stale, not a first page.
pub fn history_page_indexes(
    len: usize,
    anchor_index: Option<usize>,
    include_anchor: Option<bool>,
    descending: bool,
) -> Option<Box<dyn ExactSizeIterator<Item = usize>>> {
    let range = match (descending, anchor_index, include_anchor) {
        (_, None, None) => 0..len,
        (false, Some(anchor), Some(true)) => anchor..len,
        (false, Some(anchor), Some(false)) => anchor.saturating_add(1)..len,
        (true, Some(anchor), Some(true)) => 0..anchor.saturating_add(1),
        (true, Some(anchor), Some(false)) => 0..anchor,
        _ => return None,
    };
    if descending {
        Some(Box::new(range.rev()))
    } else {
        Some(Box::new(range))
    }
}
