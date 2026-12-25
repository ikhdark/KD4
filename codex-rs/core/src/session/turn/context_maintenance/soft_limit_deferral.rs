//! Owns when one request may exceed the soft context limit.

/// Recorded final-answer requests used at most ~1.5K output and reasoning tokens.
pub(super) const FINAL_ANSWER_TOKEN_RESERVE: i64 = 8_192;

/// Defer once for terminal synthesis or a qualified warm prefix while the
/// next request has physical headroom. Continued pressure compacts on the
/// next check, and a provider overflow still compacts and retries.
/// `active_context_tokens` is server usage plus the unsent tail, not the
/// local whole-prompt estimate.
pub(in crate::session::turn) fn can_defer_compaction_once(
    eligible: bool,
    active_context_tokens: i64,
    context_window: Option<i64>,
) -> bool {
    eligible
        && context_window.is_some_and(|window| {
            active_context_tokens.saturating_add(FINAL_ANSWER_TOKEN_RESERVE) <= window
        })
}
