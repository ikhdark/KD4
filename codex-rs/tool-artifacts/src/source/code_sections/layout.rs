//! Recognize ordinary line comments and horizontal layout without erasing executable syntax.
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use super::{SourceKind, parse_source, source_kind};

/// Not a source identity. Missing or unequal keys never justify carrying a run forward.
pub fn executable_syntax(path: &str, source: &str) -> Option<[u8; 32]> {
    let kind = source_kind(path)?;
    // Check source-sensitive names even inside nested macro arguments and computed properties.
    let sensitive: &[&str] = match kind {
        SourceKind::JavaScript | SourceKind::TypeScript => &[
            "toString", "stack", "eval", "__filename", "readFile", "readFileSync", "sourceURL",
        ],
        SourceKind::Rust => &["line", "column", "include_str", "include_bytes", "Location"],
        _ => return None,
    };
    if source.contains(['\0', '\u{2028}', '\u{2029}'])
        || source.match_indices('\r').any(|(i, _)| source.as_bytes().get(i + 1) != Some(&b'\n'))
        || source.split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '.'))
            .any(|word| word.split('.').any(|part| sensitive.contains(&part)) || word.contains("import.meta"))
    {
        return None;
    }
    let deadline = Instant::now() + Duration::from_millis(50);
    let tree = parse_source(path, source, deadline)?;
    if tree.root_node().has_error() {
        return None;
    }
    let mut cursor = tree.walk();
    let mut hash = Sha256::new();
    let mut end = 0;
    let mut newline = true;
    loop {
        if Instant::now() >= deadline {
            return None;
        }
        let node = cursor.node();
        let name = node.kind();
        let text = source.get(node.byte_range())?;
        // Read raw syntax as a unit wherever the grammar can hide significant bytes.
        // String(fn), interpolation and even a different module can observe the exact
        // source of a callable. Keep its whole span, not a list of conversion sites.
        let callable = kind.is_javascript() && matches!(name,
            "arrow_function" | "function_declaration" | "function_expression"
            | "generator_function" | "generator_function_declaration" | "method_definition"
            | "class" | "class_declaration" | "abstract_class_declaration");
        let opaque = callable || name.contains("string") || name.contains("literal")
            || matches!(name, "regex" | "comment" | "line_comment" | "block_comment"
                | "attribute_item" | "inner_attribute_item" | "token_tree" | "token_tree_pattern");
        if name.starts_with("jsx_") || matches!(name, "hash_bang_line" | "shebang" | "html_comment")
            || (matches!(name, "line_comment" | "comment") && !ordinary_comment(text))
        {
            return None;
        }
        if !opaque && node.child_count() > 0 {
            hash.update([1]);
            hash.update(node.kind_id().to_le_bytes());
            cursor.goto_first_child();
            continue;
        }
        let gap = source.get(end..node.start_byte())?;
        if !gap.bytes().all(|b| b.is_ascii_whitespace()) {
            return None;
        }
        newline |= gap.contains('\n');
        end = node.end_byte();
        if !matches!(name, "line_comment" | "comment") {
            // Preserve token boundaries, nesting and line breaks (including JS semicolon insertion).
            hash.update([2, u8::from(newline)]);
            hash.update(node.kind_id().to_le_bytes());
            hash.update(text.len().to_le_bytes());
            hash.update(text.as_bytes());
            newline = false;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return source.get(end..)?.bytes().all(|b| b.is_ascii_whitespace()).then(|| hash.finalize().into());
            }
            hash.update([0]);
        }
    }
}

fn ordinary_comment(text: &str) -> bool {
    let Some(body) = text.strip_prefix("//") else { return false };
    let body = body.trim();
    // Keep documentation, pragmas, compiler and tool directives significant.
    body.starts_with(char::is_alphabetic)
        && body.chars().all(|c| c.is_alphanumeric() || " .,?".contains(c))
        && !["eslint", "prettier", "istanbul", "c8", "v8", "tslint", "deno", "biome", "noqa"]
            .iter().any(|word| body.split_whitespace().next().is_some_and(|s| s.eq_ignore_ascii_case(word)))
}
