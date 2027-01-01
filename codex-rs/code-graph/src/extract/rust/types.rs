//! Reads written Rust types: their text with bounds filled in, and the names they use.

use tree_sitter::Node;

use super::Context;
use super::Walk;
use crate::extract::tree::field;
use crate::extract::tree::named_children;
use crate::facts::ExprId;
use crate::facts::NameId;
use crate::facts::ReferenceKind;
use crate::facts::one_line;

const TYPE_BYTES: usize = 200;

/// Names of the prelude that no workspace type replaces in practice.
const PRELUDE: [&str; 9] = ["Option", "Vec", "String", "Box", "Some", "None", "Ok", "Err", "Self"];

pub(super) fn is_prelude(name: &str) -> bool {
    PRELUDE.contains(&name)
}

impl<'s> Walk<'s, '_> {
    /// Remember the type parameters of an item, so `store: T` is known as its trait.
    pub(super) fn bind_generics(&mut self, item: Node<'_>) {
        let mut bounds = Vec::new();
        for parameter in field(item, "type_parameters").map(named_children).unwrap_or_default() {
            match parameter.kind() {
                "type_parameter" => {
                    let Some(name) = field(parameter, "name") else { continue };
                    self.generics.push((self.text(name), String::new()));
                    bounds.extend(field(parameter, "bounds").map(|bound| (self.text(name), bound)));
                }
                "type_identifier" => self.generics.push((self.text(parameter), String::new())),
                _ => {}
            }
        }
        let clause = named_children(item).into_iter().find(|child| child.kind() == "where_clause");
        for predicate in clause.map(named_children).unwrap_or_default() {
            if let (Some(left), Some(bound)) = (field(predicate, "left"), field(predicate, "bounds")) {
                bounds.push((self.text(left), bound));
            }
        }
        for (name, bound) in bounds {
            let traits = self.text(bound).trim_start_matches(':').trim();
            if let Some((_, known)) = self.generics.iter_mut().rev().find(|(generic, _)| *generic == name) {
                if !known.is_empty() {
                    known.push_str(" + ");
                }
                known.push_str(traits);
            }
        }
    }

    pub(super) fn generic_references(&mut self, item: Node<'_>, context: &Context) {
        if let Some(parameters) = field(item, "type_parameters") {
            self.type_references(parameters, context);
        }
        for child in named_children(item) {
            if child.kind() == "where_clause" {
                self.type_references(child, context);
            }
        }
    }

    fn bound_of(&self, name: &str) -> Option<&str> {
        self.generics.iter().rev().find(|(generic, _)| *generic == name).map(|(_, bound)| bound.as_str())
    }

    /// The written type on one line, with each bounded type parameter replaced by its bounds.
    pub(super) fn type_name(&mut self, node: Node<'_>) -> NameId {
        let written = self.text(node);
        if self.generics.is_empty() {
            return self.builder.intern(&one_line(written, TYPE_BYTES));
        }
        let mut replaced = String::with_capacity(written.len());
        let mut rest = written;
        while let Some(start) = rest.find(|ch: char| ch.is_alphabetic() || ch == '_') {
            let (before, tail) = rest.split_at(start);
            let end = tail.find(|ch: char| !(ch.is_alphanumeric() || ch == '_')).unwrap_or(tail.len());
            let (word, tail) = tail.split_at(end);
            replaced.push_str(before);
            match self.bound_of(word) {
                Some(bound) if !bound.is_empty() && !before.ends_with('\'') => {
                    replaced.push_str("dyn ");
                    replaced.push_str(bound);
                }
                _ => replaced.push_str(word),
            }
            rest = tail;
        }
        replaced.push_str(rest);
        self.builder.intern(&one_line(&replaced, TYPE_BYTES))
    }

    /// The path of a type without references and generic arguments.
    pub(super) fn type_path(&mut self, node: Node<'_>) -> NameId {
        let mut node = node;
        loop {
            let inner = match node.kind() {
                "generic_type" | "reference_type" | "pointer_type" => field(node, "type"),
                "dynamic_type" | "abstract_type" => field(node, "trait"),
                _ => None,
            };
            match inner {
                Some(inner) => node = inner,
                None => break,
            }
        }
        let written = one_line(self.text(node), TYPE_BYTES);
        self.builder.intern(&written)
    }

    /// A trait that a type implements or that another trait builds on.
    /// `receiver` holds the implementing type, unless the scope is the one that builds on it.
    pub(super) fn implement_reference(&mut self, written: Node<'_>, receiver: Option<ExprId>, context: &Context) {
        let mut node = written;
        while node.kind() == "generic_type" {
            for argument in field(node, "type_arguments").map(named_children).unwrap_or_default() {
                self.type_references(argument, context);
            }
            let Some(inner) = field(node, "type") else { return };
            node = inner;
        }
        let (name, qualifier) = self.path_parts(node);
        self.reference(ReferenceKind::Implement, name, qualifier, receiver, None, context);
    }

    /// The last segment of a path and the text before it.
    pub(super) fn path_parts<'tree>(&mut self, node: Node<'tree>) -> (Node<'tree>, Option<NameId>) {
        let Some(name) = field(node, "name").filter(|_| node.kind().starts_with("scoped_")) else {
            return (node, None);
        };
        let qualifier = field(node, "path").map(|path| match path.kind() {
            // `<Type as Trait>::name` and `Type<T>::name` are addressed by the bare type.
            "bracketed_type" => {
                let inner = path.named_child(0).unwrap_or(path);
                let inner = field(inner, "type").filter(|_| inner.kind() == "qualified_type").unwrap_or(inner);
                self.type_path(inner)
            }
            "generic_type" => self.type_path(path),
            _ => {
                let written = one_line(self.text(path), TYPE_BYTES);
                self.builder.intern(&written)
            }
        });
        (name, qualifier)
    }

    /// Every type name below the node.
    pub(super) fn type_references(&mut self, node: Node<'_>, context: &Context) {
        if self.depth >= super::MAX_DEPTH {
            return;
        }
        self.depth += 1;
        match node.kind() {
            "type_identifier" => {
                let name = self.text(node);
                if name != "_" && !is_prelude(name) && self.bound_of(name).is_none() {
                    self.reference(ReferenceKind::Type, node, None, None, None, context);
                }
            }
            "scoped_type_identifier" => {
                let (name, qualifier) = self.path_parts(node);
                self.reference(ReferenceKind::Type, name, qualifier, None, None, context);
                if let Some(path) = field(node, "path").filter(|path| path.kind() != "scoped_identifier") {
                    self.type_references(path, context);
                }
            }
            "scoped_identifier" => self.path_expression(node, ReferenceKind::Value, None, context),
            // The length of an array type is an expression.
            "array_type" => {
                if let Some(element) = field(node, "element") {
                    self.type_references(element, context);
                }
                if let Some(length) = field(node, "length") {
                    self.expression(length, context);
                }
            }
            "block" => self.expression(node, context),
            "macro_invocation" => self.macro_invocation(node, context),
            "lifetime" | "identifier" | "primitive_type" => {}
            _ => {
                for child in named_children(node) {
                    self.type_references(child, context);
                }
            }
        }
        self.depth -= 1;
    }
}
