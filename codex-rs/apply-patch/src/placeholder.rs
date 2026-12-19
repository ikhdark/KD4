//! Advisory detection for explicit executable stubs in committed source changes.
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use tree_sitter::Node;
use tree_sitter::Parser;

use crate::AppliedPatchDelta;
use crate::AppliedPatchFileChange;

struct AdvisoryEndpoint<'a> {
    path: &'a Path,
    before_path: &'a Path,
    before: &'a str,
    after: &'a str,
    overwritten: Option<&'a str>,
}

/// Inspect the net committed change, not patch text. Failed and rolled-back
/// hunks are not candidates. This advisory never affects the receipt.
pub(crate) fn advise(delta: &AppliedPatchDelta, out: &mut impl Write) {
    if !delta.is_exact() {
        return;
    }
    let mut endpoints = BTreeMap::new();
    for change in delta.changes() {
        let (path, before, after, overwritten) = match &change.change {
            AppliedPatchFileChange::Update {
                old_content,
                new_content,
                move_path,
                overwritten_move_content,
            } => {
                let path = if let Some(destination) = move_path {
                    endpoints.remove(&delta.endpoint_path(&change.path));
                    destination.as_path()
                } else {
                    change.path.as_path()
                };
                (
                    path,
                    old_content.as_str(),
                    new_content.as_str(),
                    overwritten_move_content.as_deref(),
                )
            }
            AppliedPatchFileChange::Add {
                content,
                overwritten_content,
            } => (
                change.path.as_path(),
                overwritten_content.as_deref().unwrap_or(""),
                content.as_str(),
                None,
            ),
            AppliedPatchFileChange::Delete { .. } => {
                endpoints.remove(&delta.endpoint_path(&change.path));
                continue;
            }
        };
        endpoints
            .entry(delta.endpoint_path(path))
            .and_modify(|entry: &mut AdvisoryEndpoint<'_>| entry.after = after)
            .or_insert(AdvisoryEndpoint {
                path,
                before_path: change.path.as_path(),
                before,
                after,
                overwritten,
            });
    }

    let (mut remaining_bytes, mut remaining_notices) = (256 * 1024usize, 8);
    for endpoint in endpoints.into_values() {
        let AdvisoryEndpoint {
            path,
            before_path,
            before,
            after,
            overwritten,
        } = endpoint;
        if remaining_notices == 0 {
            break;
        }
        let Some(extension) = path.extension() else {
            continue;
        };
        let rust = extension.eq_ignore_ascii_case("rs");
        if !rust && !extension.eq_ignore_ascii_case("py") {
            continue;
        }
        let size = before
            .len()
            .saturating_add(after.len())
            .saturating_add(overwritten.map_or(0, str::len));
        if size > 128 * 1024 || size > remaining_bytes {
            continue;
        }
        // Charge the eligible endpoint before the marker scan, even if it
        // turns out not to need parsing.
        remaining_bytes -= size;
        let has_marker = if rust {
            after.contains("todo") || after.contains("unimplemented")
        } else {
            after.contains("NotImplementedError")
        };
        if !has_marker {
            continue;
        }
        let language = if rust {
            tree_sitter_rust::LANGUAGE.into()
        } else {
            tree_sitter_python::LANGUAGE.into()
        };
        let mut parser = Parser::new();
        if parser.set_language(&language).is_err() {
            continue;
        }
        let old = match stubs(&mut parser, before, rust) {
            Some(old) => old,
            // A move can replace a file written in another language. Try
            // parsing the source first (e.g. Rust text moved from a .txt
            // file), but don't suppress the destination if the source
            // wasn't in the destination language.
            None if before_path.extension().is_none_or(|old| !old.eq_ignore_ascii_case(extension)) => BTreeMap::new(),
            None => continue,
        };
        let Some(new) = stubs(&mut parser, after, rust) else {
            continue;
        };
        // A move can preserve a stub from its source or replace an equivalent
        // destination stub. Compare against both independently; summing them
        // would let two copies of the same baseline hide a genuine increase.
        let destination = overwritten.and_then(|contents| {
            stubs(&mut parser, contents, rust).map(|stubs| (contents, stubs))
        });
        let previous_count = |key: &(Vec<&str>, &'static str)| {
            let from_source = old.get(key).map_or(0, Vec::len);
            let from_destination = destination
                .as_ref()
                .and_then(|(_, stubs)| stubs.get(key))
                .map_or(0, Vec::len);
            from_source.max(from_destination)
        };
        let mut removed_shapes = BTreeMap::<_, usize>::new();
        let baselines = std::iter::once((before, &old))
            .chain(destination.as_ref().map(|(contents, stubs)| (*contents, stubs)));
        for (source, baseline) in baselines {
            let mut shapes = BTreeMap::<_, usize>::new();
            for ((marker, scope), count) in
                unmatched_scope_counts(baseline, |key| new.contains_key(key))
            {
                if let Some(shape) = scope.shape(source) {
                    *shapes.entry((marker, shape)).or_default() += count;
                }
            }
            for (shape, count) in shapes {
                let previous = removed_shapes.entry(shape).or_default();
                *previous = (*previous).max(count);
            }
        }
        let added = unmatched_scope_counts(&new, |key| previous_count(key) > 0);
        let mut added_shapes = BTreeMap::<_, usize>::new();
        for (&(marker, scope), &count) in &added {
            if let Some(shape) = scope.shape(after) {
                *added_shapes.entry((marker, shape)).or_default() += count;
            }
        }
        let attribution: BTreeMap<_, _> = added
            .keys()
            .filter_map(|&(marker, scope)| {
                let shape = (marker, scope.shape(after)?);
                Some((
                    (marker, scope),
                    (
                        removed_shapes.get(&shape).copied().unwrap_or_default(),
                        added_shapes[&shape],
                    ),
                ))
            })
            .collect();
        for (key @ (_, marker), stubs) in new {
            let previous = previous_count(&key);
            if previous > 0 {
                let added = stubs.len().saturating_sub(previous);
                if added > 0 {
                    // Identical markers in one scope may have moved. Report the
                    // increase without guessing which occurrence is new.
                    let _ = writeln!(
                        out,
                        "Patch advisory: introduced placeholder {marker} ({added} additional occurrence(s)) in {}; review if this change requires a complete implementation.",
                        path.display()
                    );
                    remaining_notices -= 1;
                }
            } else {
                for stub in stubs {
                    let line = stub.line;
                    let counts = stub
                        .scope
                        .and_then(|scope| attribution.get(&(marker, scope)).copied());
                    match counts {
                        // Only the declaration name or enclosing scope names
                        // changed; unchanged bodies can account for all markers.
                        Some((removed, added)) if removed > 0 && removed >= added => continue,
                        // The marker count increased, but identical renamed
                        // declarations make the exact new location uncertain.
                        Some((removed, _)) if removed > 0 => {
                            let _ = writeln!(
                                out,
                                "Patch advisory: placeholder {marker} at {}:{line} may have moved or been introduced; review if this change requires a complete implementation.",
                                path.display()
                            );
                        }
                        _ => {
                            let _ = writeln!(
                                out,
                                "Patch advisory: introduced placeholder {marker} at {}:{line}; review if this change requires a complete implementation.",
                                path.display()
                            );
                        }
                    }
                    remaining_notices -= 1;
                    if remaining_notices == 0 {
                        break;
                    }
                }
            }
            if remaining_notices == 0 {
                return;
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Scope {
    kind: u16,
    start: usize,
    name_start: usize,
    name_end: usize,
    end: usize,
}

impl Scope {
    /// Compare declaration text by unmatched scope and marker, not once per
    /// repeated stub in its body. The declaration name itself is excluded.
    fn shape(self, source: &str) -> Option<(u16, &str, &str)> {
        Some((
            self.kind,
            source.get(self.start..self.name_start)?,
            source.get(self.name_end..self.end)?,
        ))
    }
}

struct Stub {
    line: usize,
    scope: Option<Scope>,
}

type Stubs<'a> = BTreeMap<(Vec<&'a str>, &'static str), Vec<Stub>>;

fn unmatched_scope_counts(
    from: &Stubs<'_>,
    has_match: impl Fn(&(Vec<&str>, &'static str)) -> bool,
) -> BTreeMap<(&'static str, Scope), usize> {
    let mut counts = BTreeMap::new();
    for (key, stubs) in from {
        if has_match(key) {
            continue;
        }
        for stub in stubs {
            if let Some(scope) = stub.scope {
                *counts.entry((key.1, scope)).or_default() += 1;
            }
        }
    }
    counts
}

fn python_expression(mut node: Node<'_>) -> Option<Node<'_>> {
    while node.kind() == "parenthesized_expression" {
        let mut cursor = node.walk();
        node = node.named_children(&mut cursor).find(|child| !child.is_extra())?;
    }
    Some(node)
}

fn stubs<'a>(
    parser: &mut Parser,
    source: &'a str,
    rust: bool,
) -> Option<Stubs<'a>> {
    let tree = parser.parse(source, None)?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let mut result = BTreeMap::<_, Vec<_>>::new();
    let text = |node: Node<'_>| node.utf8_text(source.as_bytes()).ok();
    let mut cursor = root.walk();
    let mut local_macros = BTreeMap::<&str, usize>::new();
    loop {
        let node = cursor.node();
        let marker = if rust && node.kind() == "macro_definition" {
            // Traversal is in source order. A local macro_rules! shadows a
            // bare standard name from its declaration to the enclosing end.
            if let Some(name) = node.child_by_field_name("name").and_then(text)
                && let Some(parent) = node.parent()
            {
                let end = local_macros.entry(name).or_default();
                *end = (*end).max(parent.end_byte());
            }
            None
        } else if rust && node.kind() == "macro_invocation" {
            node.child_by_field_name("macro").and_then(|target| {
                let name = crate::rust_macro::standard_name(target, source, &["std", "core"])?;
                if target.kind() != "scoped_identifier"
                    && local_macros.get(name).is_some_and(|end| target.start_byte() < *end)
                {
                    return None;
                }
                match name {
                    "todo" => Some("todo!"),
                    "unimplemented" => Some("unimplemented!"),
                    _ => None,
                }
            })
        } else if !rust && node.kind() == "raise_statement" {
            let expression = node.named_child(0).and_then(python_expression);
            let target = expression.and_then(|child| {
                if child.kind() == "call" {
                    child.child_by_field_name("function").and_then(python_expression)
                } else {
                    Some(child)
                }
            });
            (target.and_then(text) == Some("NotImplementedError"))
                .then_some("raise NotImplementedError")
        } else {
            None
        };
        if let Some(marker) = marker {
            let mut owner = Vec::new();
            let mut scope = None;
            let mut parent = node.parent();
            while let Some(item) = parent {
                if matches!(
                    item.kind(),
                    "function_item"
                        | "mod_item"
                        | "trait_item"
                        | "function_definition"
                        | "class_definition"
                        | "impl_item"
                ) && let Some(name) = item
                    .child_by_field_name("name")
                    .or_else(|| item.child_by_field_name("type"))
                    && let Some(name_text) = text(name)
                {
                    if owner.is_empty() {
                        scope = Some(Scope {
                            kind: item.kind_id(),
                            start: item.start_byte(),
                            name_start: name.start_byte(),
                            name_end: name.end_byte(),
                            end: item.end_byte(),
                        });
                    }
                    owner.push(name_text);
                    if item.kind() == "impl_item"
                        && let Some(trait_name) = item.child_by_field_name("trait").and_then(text)
                    {
                        owner.push(trait_name);
                    }
                }
                parent = item.parent();
            }
            result
                .entry((owner, marker))
                .or_default()
                .push(Stub {
                    line: node.start_position().row + 1,
                    scope,
                });
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Some(result);
            }
        }
    }
}
