//! Advisory detection for explicit executable stubs in committed source changes.
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use tree_sitter::Node;
use tree_sitter::Parser;

use crate::AppliedPatchDelta;
use crate::AppliedPatchFileChange;

/// Inspect the net committed change, not patch text. Failed and rolled-back
/// hunks are not candidates. This advisory never affects the receipt.
pub(crate) fn advise(delta: &AppliedPatchDelta, out: &mut impl Write) {
    if !delta.is_exact() {
        return;
    }
    let mut endpoints = BTreeMap::new();
    for change in delta.changes() {
        let (before, after) = match &change.change {
            AppliedPatchFileChange::Update {
                old_content,
                new_content,
                move_path: None,
                ..
            } => (old_content.as_str(), Some(new_content.as_str())),
            AppliedPatchFileChange::Add {
                content,
                overwritten_content,
            } => (
                overwritten_content.as_deref().unwrap_or(""),
                Some(content.as_str()),
            ),
            // A removed or renamed source no longer has eligible postimage bytes.
            _ => ("", None),
        };
        if let Some(after) = after {
            endpoints
                .entry(change.path.as_path())
                .and_modify(|entry: &mut (&str, &str)| entry.1 = after)
                .or_insert((before, after));
        } else {
            endpoints.remove(change.path.as_path());
        }
    }

    let (mut remaining_bytes, mut remaining_notices) = (256 * 1024usize, 8);
    for (path, (before, after)) in endpoints {
        if remaining_notices == 0 {
            break;
        }
        let rust = match Path::extension(path).and_then(|ext| ext.to_str()) {
            Some("rs") => true,
            Some("py") => false,
            _ => continue,
        };
        let size = before.len().saturating_add(after.len());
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
        let Some(old) = stubs(&mut parser, before, rust) else {
            continue;
        };
        let Some(new) = stubs(&mut parser, after, rust) else {
            continue;
        };
        let removed = unmatched_scope_counts(&old, &new);
        let added = unmatched_scope_counts(&new, &old);
        let mut removed_shapes = BTreeMap::<_, usize>::new();
        let mut added_shapes = BTreeMap::<_, usize>::new();
        for (&(marker, scope), &count) in &removed {
            if let Some(shape) = scope.shape(before) {
                *removed_shapes.entry((marker, shape)).or_default() += count;
            }
        }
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
        for ((owner, marker), stubs) in new {
            let previous = old.get(&(owner, marker)).map_or(0, Vec::len);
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
    to: &Stubs<'_>,
) -> BTreeMap<(&'static str, Scope), usize> {
    let mut counts = BTreeMap::new();
    for (key, stubs) in from {
        if to.contains_key(key) {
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
    loop {
        let node = cursor.node();
        let marker = if rust && node.kind() == "macro_invocation" {
            match node.child_by_field_name("macro").and_then(text) {
                Some("todo") => Some("todo!"),
                Some("unimplemented") => Some("unimplemented!"),
                _ => None,
            }
        } else if !rust && node.kind() == "raise_statement" {
            let expression = node.named_child(0);
            let target = expression.and_then(|child| {
                if child.kind() == "call" {
                    child.child_by_field_name("function")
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
