//! Conservative patch advisories from parser recovery, not compiler diagnostics.
use std::time::Instant;

use serde_json::json;

use super::{is_javascript, parse_source, reparse_source, source_language};

/// Count recovery nodes, not compiler diagnostics. Do not count nested ERROR
/// nodes again: parser recovery can otherwise multiply one broken construct.
fn recovery_errors(tree: &tree_sitter::Tree, deadline: Instant) -> Option<(usize, Option<usize>)> {
    let mut count = 0;
    let mut first_line = None;
    let mut cursor = tree.walk();
    loop {
        if Instant::now() >= deadline {
            return None;
        }
        let node = cursor.node();
        if node.is_error() || node.is_missing() {
            count += 1;
            first_line.get_or_insert_with(|| node.start_position().row + 1);
        } else if node.has_error() && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Some((count, first_line));
            }
        }
    }
}

/// Compare *isolated* JavaScript expressions in a counted replacement. The
/// surrounding file can be a dialect, a template or a minified bundle. Never
/// infer a whole-file syntax verdict from a fragment's recovery count.
pub fn javascript_extra_closer(before: &str, after: &str, deadline: Instant) -> Option<usize> {
    fn expression(tree: &tree_sitter::Tree) -> bool {
        let root = tree.root_node();
        !root.has_error()
            && root.named_child_count() == 1
            && root
                .named_child(0)
                .is_some_and(|n| n.kind() == "expression_statement")
    }

    if before.is_empty()
        || after.is_empty()
        || before == after
        || before.len().max(after.len()) > 8192
        || !after.contains([')', ']', '}'])
    {
        return None;
    }
    let new = parse_source("fragment.js", after, deadline)?;
    let mut node = new.root_node();
    if !node.has_error() {
        return None;
    }
    // Follow the first error branch only. A recovery spanning several
    // tokens, a missing token or a fragment boundary is not precise enough.
    while !node.is_error() {
        let mut cursor = node.walk();
        node = node.children(&mut cursor).find(tree_sitter::Node::has_error)?;
        if Instant::now() >= deadline {
            return None;
        }
    }
    let span = node.byte_range();
    if !matches!(after.get(span.clone())?, ")" | "]" | "}")
        || after[..span.start].trim().is_empty()
        || after[span.end..].trim().is_empty()
        || !expression(&parse_source("fragment.js", before, deadline)?)
    {
        return None;
    }
    // Localize the evidence: the one token must explain all recovery.
    // This is a parser probe only, never a suggested or automatic write.
    let mut without = after.to_owned();
    without.replace_range(span.clone(), "");
    expression(&parse_source("fragment.js", &without, deadline)?).then_some(span.start)
}

const SYNTAX_COMPARISON_UNAVAILABLE: &str =
    "Syntax comparison unavailable; no compilation or correctness evidence.";
const SYNTAX_CHECK_BUDGET_EXHAUSTED: &str =
    "Shared syntax-check time budget exhausted; this and later Rust/Python files in this patch were not compared. No compilation or correctness evidence.";

fn possible_syntax_regression(
    language: &str,
    before_errors: impl std::fmt::Display,
    after_errors: impl std::fmt::Display,
) -> String {
    format!("Possible {language} syntax regression: parser recovery errors increased from {before_errors} to {after_errors}. Parsing is not compilation or correctness evidence.")
}

/// Deliberately conservative: only an increased recovery count is advisory
/// evidence of a possible regression. Equal/decreased counts may hide new errors,
/// but must not blame moved or differently recovered pre-existing errors.
///
/// The caller compares one receipt's files against one shared deadline and
/// owns `budget_reported`: exhaustion is reported once, on the first file it
/// stops; later comparisons requiring the parser under that deadline return None.
pub fn syntax_regression(
    before_path: &str,
    path: &str,
    before: &str,
    after: &str,
    deadline: Instant,
    budget_reported: &mut bool,
) -> Option<serde_json::Value> {
    // JS-family files (including TypeScript and TSX) can use dialect syntax
    // outside the selected grammar. Keep isolated JS checks separate.
    // PowerShell support is retrieval-only, independent of the command safety AST.
    if is_javascript(path) || super::is_powershell(path) {
        return None;
    }
    let (language, grammar) = source_language(path)?;
    let skipped = |reason| json!({
        "kind": "syntax_check_skipped", "path": path, "language": language,
        "advisory": true, "reason": reason,
        "message": SYNTAX_COMPARISON_UNAVAILABLE,
    });
    // A move can change grammars even with identical bytes. Check the actual
    // grammar, not just its display name, before treating a move as a no-op.
    if source_language(before_path) != Some((language, grammar)) {
        return Some(skipped("language_changed"));
    }
    if before == after {
        return None;
    }
    // Bound synchronous advisory work across the entire receipt, using the
    // caller's shared deadline. Never make patch success depend on parsing.
    if before.len().max(after.len()) > 1024 * 1024 {
        return Some(skipped("source_size_limit"));
    }
    let compare = || {
        let old = parse_source(path, before, deadline)?;
        let (old_count, _) = recovery_errors(&old, deadline)?;
        // An error-free before tree seeds the after parse. A reparse that
        // meets recovery is discarded, so a nonzero count always comes from
        // a parse from nothing.
        let new = reparse_source(path, before, &old, after, deadline)
            .or_else(|| parse_source(path, after, deadline))?;
        let (new_count, first_line) = recovery_errors(&new, deadline)?;
        Some((old_count, new_count, first_line))
    };
    let Some((before_errors, after_errors, first_line)) = compare() else {
        let mut skip = skipped("parser_unavailable_or_budget_exhausted");
        if Instant::now() >= deadline {
            if std::mem::replace(budget_reported, true) {
                return None;
            }
            skip["message"] = json!(SYNTAX_CHECK_BUDGET_EXHAUSTED);
        }
        return Some(skip);
    };
    (after_errors > before_errors).then(|| json!({
        "kind": "syntax_regression", "path": path, "language": language,
        "parser": "tree-sitter", "advisory": true,
        "before_errors": before_errors, "after_errors": after_errors,
        // Recovery can be downstream of the actual mistake, or pre-existing.
        "first_recovery_line": first_line,
        "message": possible_syntax_regression(language, before_errors, after_errors),
    }))
}
