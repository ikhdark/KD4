//! A token tree accepts statements that Rust's formatting macros cannot consume.
use std::collections::HashMap;
use std::collections::HashSet;
use std::ops::ControlFlow;
use std::path::Path;

use tree_sitter::Parser;
use tree_sitter::Point;

use crate::ApplyPatchError;

const MACROS: &[&str] = &[
    "write", "writeln", "print", "println", "eprint", "eprintln", "format", "format_args",
];

pub(super) fn rust_path(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
}

pub(super) fn candidate(source: &str) -> bool {
    source.len() <= 1024 * 1024
        && source.contains(';')
        && source.contains('!')
        && MACROS.iter().any(|name| source.contains(name))
}

struct Finding<'a> {
    invocation: &'a str,
    target: &'a str,
    start: Point,
    semicolon: Point,
}

fn semicolon_inside_macro(
    path: impl std::fmt::Display,
    row: usize,
    column: usize,
    target: impl std::fmt::Display,
    macro_row: usize,
) -> String {
    format!(
        "{path}:{row}:{column}: new top-level semicolon inside {target}! arguments (macro starts on candidate line {macro_row}). \
        Check the insertion site; place a standalone statement outside the invocation. No files were changed."
    )
}

/// Only compare complete candidates. Count identical old invocations so moving
/// one or changing lines above it does not make it a new failure.
pub(super) fn regression(
    path: &Path,
    before: &str,
    after: &str,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<ApplyPatchError> {
    if before == after || !candidate(after) || before.len() > 1024 * 1024 {
        return None;
    }
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_rust::LANGUAGE.into()).ok()?;
    let findings = scan(&mut parser, after, cancelled)?;
    if findings.is_empty() {
        return None;
    }
    let mut existing = HashMap::new();
    if candidate(before) {
        for old in scan(&mut parser, before, cancelled)? {
            *existing.entry(old.invocation).or_insert(0usize) += 1;
        }
    }
    for finding in findings {
        if let Some(count) = existing.get_mut(finding.invocation)
            && *count > 0
        {
            *count -= 1;
            continue;
        }
        return Some(ApplyPatchError::ComputeReplacements(semicolon_inside_macro(path.display(), finding.semicolon.row + 1, finding.semicolon.column + 1, finding.target, finding.start.row + 1)));
    }
    None
}

fn scan<'a>(
    parser: &mut Parser,
    source: &'a str,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<Finding<'a>>> {
    let mut progress = |_: &tree_sitter::ParseState| {
        if cancelled() { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
    };
    let tree = parser.parse_with_options(
        &mut |offset, _| &source.as_bytes()[offset..],
        None,
        Some(tree_sitter::ParseOptions::new().progress_callback(&mut progress)),
    )?;
    let mut cursor = tree.walk();
    let mut local = HashSet::new();
    let mut findings = Vec::new();
    loop {
        let node = cursor.node();
        match node.kind() {
            "macro_definition" => {
                if let Some(name) = node.child_by_field_name("name") {
                    local.insert(&source[name.byte_range()]);
                }
            }
            "macro_invocation" if !node.has_error() => {
                let target_node = node.child_by_field_name("macro")?;
                let target = &source[target_node.byte_range()];
                let name = crate::rust_macro::standard_name(
                    target_node, source, &["std", "core", "alloc", "::"],
                );
                // Only direct punctuation counts. Blocks, arrays, nested macro
                // arguments, strings, chars and comments are separate subtrees.
                if name.is_some_and(|name| MACROS.contains(&name))
                    && let Some(args) = node.named_children(&mut node.walk()).find(|n| n.kind() == "token_tree")
                    && let Some(semi) = args.children(&mut args.walk()).find(|n| n.kind() == ";")
                {
                    findings.push(Finding {
                        invocation: &source[node.byte_range()],
                        target,
                        start: node.start_position(),
                        semicolon: semi.start_position(),
                    });
                }
            }
            _ if cursor.goto_first_child() => continue,
            _ => {}
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                // A local macro_rules! can give a bare name a different grammar.
                findings.retain(|finding| !local.contains(finding.target));
                return Some(findings);
            }
        }
    }
}
