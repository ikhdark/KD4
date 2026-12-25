//! Owns naming a long list in a message without flooding it.

/// Most paths one completion message names; the rest are counted.
const MAX_LISTED_COMPLETION_PATHS: usize = 10;

/// Joins at most ten paths and counts the rest, so a large change set cannot
/// flood a completion message.
pub(crate) fn bounded_path_list(paths: &[String]) -> String {
    let listed = paths
        .iter()
        .take(MAX_LISTED_COMPLETION_PATHS)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    match paths.len().saturating_sub(MAX_LISTED_COMPLETION_PATHS) {
        0 => listed,
        more => format!("{listed}, and {more} more"),
    }
}
