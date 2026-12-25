//! Owns the advisory about suspicious JavaScript replacement text.

use codex_apply_patch::ApplyPatchAction;

fn extra_closing_delimiter(
    chunk: impl std::fmt::Display,
    offset: impl std::fmt::Display,
) -> String {
    format!("Check a possible extra closing delimiter in codex-replace chunk {chunk} at UTF-8 byte {offset} (zero-based). Only the isolated replacement was parsed as a JavaScript expression, not the file.")
}

// Counted edits can target a few bytes inside multi-megabyte bundles. Inspect
// the verified literals, not a truncated display diff or a later filesystem read.
pub(super) fn javascript_literal_note(
    action: &ApplyPatchAction,
    delta: &codex_apply_patch::AppliedPatchDelta,
) -> Option<serde_json::Value> {
    let [change] = delta.changes() else {
        return None;
    };
    let extension = change.path.extension()?.to_str()?;
    if !delta.is_exact()
        || change.write_receipt.is_none()
        || !["js", "mjs", "cjs"]
            .iter()
            .any(|ext| extension.eq_ignore_ascii_case(ext))
    {
        return None;
    }
    let chunks = action.single_site_literals(change.path_uri())?;
    let (chunk, offset) = review_literals(chunks)?;
    Some(serde_json::json!({
        "kind": "javascript_fragment_syntax", "advisory": true,
        "path": change.path, "chunk": chunk, "replacement_byte": offset,
        "message": extra_closing_delimiter(chunk, offset),
    }))
}

fn review_literals<'a>(
    chunks: impl Iterator<Item = (usize, &'a str, &'a str)>,
) -> Option<(usize, usize)> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(8);
    let mut budget = 65536usize;
    for (index, removed, added) in chunks.take(64) {
        if std::time::Instant::now() >= deadline {
            break;
        }
        budget = budget.checked_sub(removed.len() + added.len())?;
        if removed.len().max(added.len()) > 8192 {
            continue;
        }
        let old: String = serde_json::from_str(removed).ok()?;
        let new: String = serde_json::from_str(added).ok()?;
        if let Some(pos) = codex_tool_artifacts::source::code_sections::javascript_extra_closer(
            &old, &new, deadline,
        ) {
            return Some((index, pos));
        }
    }
    None
}
