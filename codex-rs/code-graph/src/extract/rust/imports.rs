//! Expands Rust `use` declarations into one import per name.

use tree_sitter::Node;

use super::Context;
use super::Walk;
use crate::extract::tree::field;
use crate::extract::tree::line;
use crate::extract::tree::named_children;
use crate::facts::Import;

impl Walk<'_, '_> {
    pub(super) fn use_declaration(&mut self, node: Node<'_>, context: &Context) {
        let exported = named_children(node).iter().any(|child| child.kind() == "visibility_modifier");
        let Some(argument) = field(node, "argument") else { return };
        // Nested lists can be deep in generated preludes, so keep the work on the heap.
        let mut pending = vec![(argument, String::new())];
        while let Some((node, prefix)) = pending.pop() {
            match node.kind() {
                "use_list" => {
                    pending.extend(named_children(node).into_iter().rev().map(|child| (child, prefix.clone())));
                }
                "scoped_use_list" => {
                    let prefix = field(node, "path").map_or(prefix.clone(), |path| self.join(&prefix, path));
                    if let Some(list) = field(node, "list") {
                        pending.push((list, prefix));
                    }
                }
                "use_wildcard" => {
                    let path = node.named_child(0).map_or(prefix.clone(), |path| self.join(&prefix, path));
                    self.import(node, "", &path, true, exported, context);
                }
                "use_as_clause" => {
                    let (Some(path), Some(alias)) = (field(node, "path"), field(node, "alias")) else { continue };
                    let path = self.import_path(&prefix, path);
                    self.import(node, self.text(alias), &path, false, exported, context);
                }
                "identifier" | "scoped_identifier" | "self" | "crate" | "super" => {
                    let path = self.import_path(&prefix, node);
                    let alias = path.rsplit("::").next().unwrap_or(&path).to_owned();
                    self.import(node, &alias, &path, false, exported, context);
                }
                _ => {}
            }
        }
    }

    fn join(&self, prefix: &str, path: Node<'_>) -> String {
        let written: String = self.text(path).split_whitespace().collect();
        let written = written.trim_start_matches("::");
        if prefix.is_empty() { written.to_owned() } else { format!("{prefix}::{written}") }
    }

    /// `use a::{self}` names `a` itself.
    fn import_path(&self, prefix: &str, path: Node<'_>) -> String {
        if path.kind() == "self" && !prefix.is_empty() { prefix.to_owned() } else { self.join(prefix, path) }
    }

    fn import(&mut self, node: Node<'_>, alias: &str, path: &str, glob: bool, exported: bool, context: &Context) {
        let strip = |name: &str| name.replace("r#", "");
        let import = Import {
            alias: self.builder.intern(&strip(alias)),
            source: self.builder.intern(&strip(path)),
            item: None,
            glob,
            exported,
            module: context.module,
            line: line(node),
        };
        self.builder.facts.imports.push(import);
    }
}
