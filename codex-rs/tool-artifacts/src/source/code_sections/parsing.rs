//! Owns parsing source text under a deadline, with reuse of an earlier tree.

use std::time::Instant;

use super::language::source_language;

pub(super) fn parse_source(path: &str, source: &str, deadline: Instant) -> Option<tree_sitter::Tree> {
    parse_observed(path, source, deadline, None)
}

pub(super) fn parse_observed(
    path: &str, source: &str, deadline: Instant,
    mut observation: Option<&mut super::super::structural_metrics::Observation>,
) -> Option<tree_sitter::Tree> {
    if Instant::now() >= deadline {
        return None;
    }
    let initialized = Instant::now();
    let (_, language) = source_language(path)?;
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&language).ok()?;
    if let Some(metrics) = observation.as_deref_mut() {
        *metrics.init_ns.get_or_insert(0) += initialized.elapsed().as_nanos() as u64;
        metrics.cancelled.get_or_insert(false);
    }
    let mut cancelled = |_: &tree_sitter::ParseState| {
        if Instant::now() >= deadline {
            if let Some(metrics) = observation.as_deref_mut() {
                metrics.cancelled = Some(true);
            }
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    };
    parser.parse_with_options(
        &mut |offset, _| &source.as_bytes()[offset..],
        None,
        Some(tree_sitter::ParseOptions::new().progress_callback(&mut cancelled)),
    )
}

/// Rows end at `\n` only and columns count bytes, as in the parser's lexer.
fn advance_point(mut point: tree_sitter::Point, bytes: &[u8]) -> tree_sitter::Point {
    match memchr::memrchr(b'\n', bytes) {
        Some(last) => {
            point.row += memchr::memchr_iter(b'\n', bytes).count();
            point.column = bytes.len() - last - 1;
        }
        None => point.column += bytes.len(),
    }
    point
}

/// The one edit that turns `old` into `new`: everything between their common
/// byte prefix and suffix. Both ends sit on character boundaries, as an
/// editor's edits do. Keep the edit aligned to whole characters even when
/// the lexer's lookahead covers the entire next code point.
fn spanning_edit(old: &str, new: &str) -> tree_sitter::InputEdit {
    let (old_bytes, new_bytes) = (old.as_bytes(), new.as_bytes());
    let shared = old_bytes.iter().zip(new_bytes).take_while(|(a, b)| a == b).count();
    // The shared bytes are the same text, so one boundary serves both sides.
    let start = old.floor_char_boundary(shared);
    let suffix = old_bytes[start..].iter().rev().zip(new_bytes[start..].iter().rev())
        .take_while(|(a, b)| a == b).count();
    let old_end = old.ceil_char_boundary(old.len() - suffix);
    let new_end = new.len() - (old.len() - old_end);
    let start_position = advance_point(tree_sitter::Point::default(), &old_bytes[..start]);
    tree_sitter::InputEdit {
        start_byte: start,
        old_end_byte: old_end,
        new_end_byte: new_end,
        start_position,
        old_end_position: advance_point(start_position, &old_bytes[start..old_end]),
        new_end_position: advance_point(start_position, &new_bytes[start..new_end]),
    }
}

/// Parse `source` reusing the unchanged subtrees of `old_tree`, an earlier
/// parse of `old_source` in this path's language. None means the caller parses
/// from nothing. Only an error-free tree built from an error-free tree is
/// returned. The parser never reuses an ERROR or MISSING node itself, but it
/// does reuse an unchanged ancestor that holds one, and recovery weighs its
/// alternatives against the whole parse stack, so a tree with recovery in it
/// is not known to equal a parse from nothing.
pub(super) fn reparse_source(
    path: &str,
    old_source: &str,
    old_tree: &tree_sitter::Tree,
    source: &str,
    deadline: Instant,
) -> Option<tree_sitter::Tree> {
    reparse_observed(path, old_source, old_tree, source, deadline, None)
}

pub(super) fn reparse_observed(
    path: &str, old_source: &str, old_tree: &tree_sitter::Tree, source: &str, deadline: Instant,
    mut observation: Option<&mut super::super::structural_metrics::Observation>,
) -> Option<tree_sitter::Tree> {
    if old_tree.root_node().has_error() || Instant::now() >= deadline {
        return None;
    }
    // Tree coordinates are 32-bit.
    if u32::try_from(old_source.len().max(source.len())).is_err() {
        return None;
    }
    let edit = spanning_edit(old_source, source);
    // An edit across most of the file leaves little to reuse, and marking it
    // copies every old node it touches.
    let replaced = edit.old_end_byte - edit.start_byte;
    let inserted = edit.new_end_byte - edit.start_byte;
    if replaced.max(inserted) > source.len() / 2 {
        return None;
    }
    let initialized = Instant::now();
    let (_, language) = source_language(path)?;
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&language).ok()?;
    if let Some(metrics) = observation.as_deref_mut() {
        *metrics.init_ns.get_or_insert(0) += initialized.elapsed().as_nanos() as u64;
        metrics.cancelled.get_or_insert(false);
    }
    // The copy shares nodes with the caller's tree; the edit rewrites only its
    // own copies of the nodes it touches.
    let mut edited = old_tree.clone();
    edited.edit(&edit);
    let mut cancelled = |state: &tree_sitter::ParseState| {
        // Once every candidate parse is recovering, the result holds an error
        // and would be discarded below.
        if state.has_error() || Instant::now() >= deadline {
            if let Some(metrics) = observation.as_deref_mut() {
                metrics.cancelled = Some(true);
            }
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    };
    let tree = parser.parse_with_options(
        &mut |offset, _| source.as_bytes().get(offset..).unwrap_or_default(),
        Some(&edited),
        Some(tree_sitter::ParseOptions::new().progress_callback(&mut cancelled)),
    )?;
    (!tree.root_node().has_error()).then_some(tree)
}
