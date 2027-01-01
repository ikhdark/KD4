//! Reads what Python expressions and annotations refer to, and the types a file states for them.

use std::borrow::Cow;

use tree_sitter::Node;

use super::Step;
use super::Walker;
use crate::extract::tree::field;
use crate::extract::tree::lexical::Binding;
use crate::extract::tree::lexical::Target;
use crate::extract::tree::named_children;
use crate::facts::ExprId;
use crate::facts::ReferenceKind;
use crate::facts::TypeExpr;

/// Longest `a.b.c` that is followed as a path.
const MAX_PATH_SEGMENTS: usize = 8;

/// Expressions looked at to find the type of one value.
const TYPE_BUDGET: u8 = 16;

/// Classes are capitalised by convention, and a call of one builds a value of it.
fn names_class(path: &str) -> bool {
    let name = path.rsplit_once('.').map_or(path, |(_, name)| name);
    name.trim_start_matches('_').starts_with(char::is_uppercase)
}

impl<'t, 's> Walker<'t, 's, '_> {
    /// `a.b.c` as written when `a` is not a local. `None` for any other expression.
    pub(super) fn path(&self, node: Node<'t>) -> Option<Cow<'s, str>> {
        let mut names = Vec::new();
        let mut current = node;
        while current.kind() == "attribute" && names.len() < MAX_PATH_SEGMENTS {
            names.push(self.text(field(current, "attribute")?));
            current = field(current, "object")?;
        }
        if current.kind() != "identifier" {
            return None;
        }
        let first = self.text(current);
        if self.scopes.is_local(first) {
            return None;
        }
        if names.is_empty() {
            return Some(Cow::Borrowed(first));
        }
        names.push(first);
        names.reverse();
        Some(Cow::Owned(names.join(".")))
    }

    pub(super) fn type_of(&mut self, node: Node<'t>) -> ExprId {
        self.type_within(node, &mut TYPE_BUDGET.clone())
    }

    fn type_within(&mut self, node: Node<'t>, budget: &mut u8) -> ExprId {
        let unknown = self.scopes.unknown;
        if *budget == 0 {
            return unknown;
        }
        *budget -= 1;
        match node.kind() {
            "identifier" => {
                let name = self.text(node);
                match self.scopes.lookup(name) {
                    Some(Binding::Local(value)) => value,
                    Some(Binding::Symbol) | None => self.named(name),
                }
            }
            "attribute" => match self.path(node) {
                Some(path) => self.named(&path),
                None => self.member_type(node, false, budget),
            },
            "call" => self.call_type(node, budget),
            "await" | "parenthesized_expression" => match node.named_child(0) {
                Some(inner) => self.type_within(inner, budget),
                None => unknown,
            },
            "named_expression" => match field(node, "value") {
                Some(value) => self.type_within(value, budget),
                None => unknown,
            },
            "assignment" => match field(node, "right") {
                Some(right) => self.type_within(right, budget),
                None => unknown,
            },
            "boolean_operator" => {
                let right = field(node, "right");
                match field(node, "operator").map(|operator| operator.kind()) {
                    Some("or") => self.either_type(field(node, "left"), right, budget),
                    _ => self.either_type(right, None, budget),
                }
            }
            // `a if condition else b`
            "conditional_expression" => {
                self.either_type(node.named_child(0), node.named_child(2), budget)
            }
            _ => unknown,
        }
    }

    fn call_type(&mut self, node: Node<'t>, budget: &mut u8) -> ExprId {
        let unknown = self.scopes.unknown;
        let Some(function) = field(node, "function") else {
            return unknown;
        };
        let Some(path) = self.path(function) else {
            // `cls()` builds the class that the method belongs to.
            if function.kind() == "identifier" {
                let owner = self.scopes.builder.expression(TypeExpr::Owner);
                return if self.type_within(function, budget) == owner {
                    owner
                } else {
                    unknown
                };
            }
            return self.member_type(function, true, budget);
        };
        match &*path {
            "super" => match self.scopes.context().base {
                Some(base) => self.scopes.builder.expression(TypeExpr::Written(base)),
                None => unknown,
            },
            path if path == "cast" || path.ends_with(".cast") => {
                let written =
                    field(node, "arguments").and_then(|arguments| arguments.named_child(0));
                let written = written
                    .map(|written| self.text(written))
                    .unwrap_or_default();
                self.scopes.written(written)
            }
            path if names_class(path) => self.scopes.written(path),
            path => {
                let path = self.scopes.builder.intern(path);
                self.scopes.builder.expression(TypeExpr::Call(path))
            }
        }
    }

    fn named(&mut self, path: &str) -> ExprId {
        let path = self.scopes.builder.intern(path);
        self.scopes.builder.expression(TypeExpr::Named(path))
    }

    fn member_type(&mut self, member: Node<'t>, called: bool, budget: &mut u8) -> ExprId {
        let parts = (member.kind() == "attribute")
            .then(|| field(member, "object").zip(field(member, "attribute")))
            .flatten();
        let Some((object, name)) = parts else {
            return self.scopes.unknown;
        };
        let base = self.type_within(object, budget);
        self.scopes.member_type(base, self.text(name), called)
    }

    fn either_type(
        &mut self,
        first: Option<Node<'t>>,
        second: Option<Node<'t>>,
        budget: &mut u8,
    ) -> ExprId {
        for node in first.into_iter().chain(second) {
            let found = self.type_within(node, budget);
            if found != self.scopes.unknown {
                return found;
            }
        }
        self.scopes.unknown
    }

    /// Refers to a name on its own, unless it is a local.
    pub(super) fn refer_bare(
        &mut self,
        node: Node<'t>,
        kind: ReferenceKind,
        arguments: Option<u16>,
    ) {
        let name = self.text(node);
        if !self.scopes.is_local(name) {
            self.scopes.refer(node, name, kind, Target::Bare, arguments);
        }
    }

    /// Refers to the dotted `path` that `at` was written with.
    pub(super) fn refer_path(
        &mut self,
        at: Node<'t>,
        path: &str,
        kind: ReferenceKind,
        arguments: Option<u16>,
    ) {
        let (target, name) = match path.rsplit_once('.') {
            Some((qualifier, name)) => (Target::Path(qualifier), name),
            None => (Target::Bare, path),
        };
        self.scopes.refer(at, name, kind, target, arguments);
    }

    /// `object.name`. The object is read as an expression of its own.
    pub(super) fn attribute(
        &mut self,
        node: Node<'t>,
        kind: ReferenceKind,
        arguments: Option<u16>,
    ) {
        let Some((object, attribute)) = field(node, "object").zip(field(node, "attribute")) else {
            return self.queue_children(node);
        };
        self.queue(Some(object));
        let name = self.text(attribute);
        if let Some(path) = self.path(object) {
            self.scopes
                .refer(attribute, name, kind, Target::Path(&path), arguments);
        } else {
            let value = self.type_of(object);
            self.scopes
                .refer(attribute, name, kind, Target::Member(value), arguments);
        }
    }

    pub(super) fn call(&mut self, node: Node<'t>) {
        let arguments = field(node, "arguments");
        self.queue(arguments);
        if let Some(function) = field(node, "function") {
            let count = arguments.and_then(argument_count);
            self.callee(function, None, count);
        }
    }

    pub(super) fn decorator(&mut self, node: Node<'t>) {
        let Some(expression) = node.named_child(0) else {
            return;
        };
        if expression.kind() != "call" {
            return self.callee(expression, Some(ReferenceKind::Macro), None);
        }
        let arguments = field(expression, "arguments");
        self.queue(arguments);
        if let Some(function) = field(expression, "function") {
            self.callee(
                function,
                Some(ReferenceKind::Macro),
                arguments.and_then(argument_count),
            );
        }
    }

    /// Without a kind, the name decides between a call and building a value.
    fn callee(&mut self, function: Node<'t>, kind: Option<ReferenceKind>, arguments: Option<u16>) {
        let kind = kind.unwrap_or_else(|| match self.path(function) {
            Some(path) if names_class(&path) => ReferenceKind::Construct,
            _ => ReferenceKind::Call,
        });
        match function.kind() {
            "identifier" => self.refer_bare(function, kind, arguments),
            "attribute" => self.attribute(function, kind, arguments),
            _ => self.queue(Some(function)),
        }
    }

    /// Reads an annotation, where names mean types and strings hold names.
    pub(super) fn type_position(&mut self, node: Node<'t>) {
        match node.kind() {
            "identifier" => self.refer_bare(node, ReferenceKind::Type, None),
            "attribute" => {
                if let Some(path) = self.path(node) {
                    let at = field(node, "attribute").unwrap_or(node);
                    self.refer_path(at, &path, ReferenceKind::Type, None);
                }
            }
            "string" => self.forward_references(node),
            "generic_type" | "subscript" => {
                let mut parts: Vec<Node<'t>> = Vec::new();
                for part in named_children(node) {
                    if part.kind() == "type_parameter" {
                        parts.extend(named_children(part));
                    } else {
                        parts.push(part);
                    }
                }
                let head = parts
                    .first()
                    .map(|head| self.text(*head))
                    .unwrap_or_default();
                let mut metadata = Vec::new();
                match head.rsplit('.').next() {
                    // Its arguments are values.
                    Some("Literal") => parts.truncate(1),
                    Some("Annotated") => metadata = parts.split_off(parts.len().min(2)),
                    _ => {}
                }
                self.queue_all(metadata);
                self.steps.extend(parts.into_iter().rev().map(Step::Type));
            }
            "call" | "lambda" | "conditional_expression" => self.queue(Some(node)),
            "comment" => {}
            _ => {
                let children = named_children(node).into_iter().rev();
                self.steps.extend(children.map(Step::Type));
            }
        }
    }

    /// The names inside a quoted annotation such as `"list[Store]"`.
    fn forward_references(&mut self, string: Node<'t>) {
        for content in named_children(string) {
            if content.kind() != "string_content" {
                continue;
            }
            let text = self.text(content);
            for name in text.split(|ch: char| !(ch.is_alphanumeric() || ch == '_' || ch == '.')) {
                let first = name.split('.').next().unwrap_or_default();
                if name != "None"
                    && name.starts_with(|ch: char| ch.is_alphabetic() || ch == '_')
                    && !self.scopes.is_local(first)
                {
                    self.refer_path(
                        content,
                        name.trim_end_matches('.'),
                        ReferenceKind::Type,
                        None,
                    );
                }
            }
        }
    }
}

/// Counts keyword arguments too. `None` when an unpacked argument hides the count.
fn argument_count(arguments: Node<'_>) -> Option<u16> {
    if arguments.kind() == "generator_expression" {
        return Some(1);
    }
    let mut count = 0_u16;
    for argument in named_children(arguments) {
        match argument.kind() {
            "list_splat" | "dictionary_splat" => return None,
            "comment" => {}
            _ => count = count.saturating_add(1),
        }
    }
    Some(count)
}
