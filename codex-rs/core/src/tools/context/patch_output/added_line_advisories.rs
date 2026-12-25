//! Owns the advisories raised about lines a patch added.

use serde_json::Value as JsonValue;

#[allow(clippy::type_complexity)]
pub(super) fn scan_added_lines(
    diagnostics: &mut Vec<JsonValue>,
    syntax_changes: std::collections::BTreeMap<
        std::path::PathBuf,
        (
            &std::path::Path,
            &str,
            &str,
            Option<similar::TextDiff<'_, '_, str>>,
        ),
    >,
) {
    let syntax_deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
    let mut syntax_budget_reported = false;
    for (path, (before_path, before, after, display_diff)) in syntax_changes {
        let diff =
            display_diff.unwrap_or_else(|| similar::TextDiff::from_lines(before, after));
        // Match the LF-based coordinates of the published unified diff.
        for hunk in diff.unified_diff().context_radius(0).iter_hunks() {
            for change in hunk.iter_changes() {
                if change.tag() != similar::ChangeTag::Insert {
                    continue;
                }
                let text = change.value().trim_end_matches(['\r', '\n']);
                let mut kinds = Vec::new();
                if text.ends_with([' ', '\t']) {
                    kinds.push("trailing_whitespace");
                }
                let indentation =
                    &text[..text.len() - text.trim_start_matches([' ', '\t']).len()];
                if indentation.contains(" \t") {
                    kinds.push("space_before_tab");
                }
                if ["<<<<<<<", "=======", ">>>>>>>", "|||||||"]
                    .iter()
                    .any(|marker| {
                        text.strip_prefix(marker).is_some_and(|rest| {
                            rest.is_empty() || rest.starts_with(char::is_whitespace)
                        })
                    })
                {
                    kinds.push("conflict_marker");
                }
                for kind in kinds {
                    diagnostics.push(serde_json::json!({
                        "path": path, "line": change.new_index().unwrap_or(0) + 1,
                        "kind": kind,
                    }));
                }
            }
        }
        if let Some(warning) = codex_tool_artifacts::source::code_sections::syntax_regression(
            &before_path.to_string_lossy(),
            &path.to_string_lossy(),
            before,
            after,
            syntax_deadline,
            &mut syntax_budget_reported,
        ) {
            diagnostics.push(warning);
        }
    }
}
