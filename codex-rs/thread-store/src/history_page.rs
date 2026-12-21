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
