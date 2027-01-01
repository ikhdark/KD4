//! Reads what JavaScript expressions refer to, and what their own file says about their types.

use std::borrow::Cow;

use tree_sitter::Node;

use super::Walker;
use super::bindings::is_function;
use crate::extract::tree::field;
use crate::extract::tree::lexical::Binding;
use crate::extract::tree::lexical::Context;
use crate::extract::tree::lexical::Target;
use crate::extract::tree::named_children;
use crate::facts::ExprId;
use crate::facts::ReferenceKind;
use crate::facts::TypeExpr;

/// Longest `a.b.c` that is followed as a path.
const MAX_PATH_SEGMENTS: usize = 8;

/// Expressions looked at to find the type of one value.
const TYPE_BUDGET: u8 = 16;

/// Functions whose callbacks hold tests.
const TEST_BLOCKS: [&str; 10] = [
    "describe",
    "it",
    "test",
    "suite",
    "before",
    "after",
    "beforeEach",
    "afterEach",
    "beforeAll",
    "afterAll",
];

impl<'t, 's> Walker<'t, 's, '_> {
    /// Looks through parentheses, casts and `Object.freeze`, and collects the types passed on the way.
    pub(super) fn unwrapped(&self, value: Node<'t>, types: &mut Vec<Node<'t>>) -> Node<'t> {
        let mut value = value;
        loop {
            let inner = match value.kind() {
                "parenthesized_expression" | "non_null_expression" => value.named_child(0),
                "as_expression" | "satisfies_expression" => {
                    types.extend(value.named_child(1));
                    value.named_child(0)
                }
                "type_assertion" => {
                    types.extend(value.named_child(0));
                    value.named_child(1)
                }
                "call_expression"
                    if field(value, "function")
                        .is_some_and(|called| self.text(called) == "Object.freeze") =>
                {
                    field(value, "arguments").and_then(|arguments| arguments.named_child(0))
                }
                _ => return value,
            };
            match inner {
                Some(inner) => value = inner,
                None => return value,
            }
        }
    }

    /// `a.b.c` as written when `a` is not a local. `None` for any other expression.
    pub(super) fn path(&self, node: Node<'t>) -> Option<Cow<'s, str>> {
        let mut names = Vec::new();
        let mut current = node;
        while current.kind() == "member_expression" && names.len() < MAX_PATH_SEGMENTS {
            let property =
                field(current, "property").filter(|name| name.kind() == "property_identifier")?;
            names.push(self.text(property));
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
            "this" if self.scopes.context().owner.is_some() => {
                self.scopes.builder.expression(TypeExpr::Owner)
            }
            "super" => match self.scopes.context().base {
                Some(base) => self.scopes.builder.expression(TypeExpr::Written(base)),
                None => unknown,
            },
            "identifier" => {
                let name = self.text(node);
                match self.scopes.lookup(name) {
                    Some(Binding::Local(value)) => value,
                    Some(Binding::Symbol) | None => self.named(name),
                }
            }
            "new_expression" => {
                match field(node, "constructor").and_then(|constructor| self.path(constructor)) {
                    Some(path) => self.scopes.written(&path),
                    None => unknown,
                }
            }
            "call_expression" => {
                let Some(function) = field(node, "function") else {
                    return unknown;
                };
                if self.module_source(node).is_some() {
                    return unknown;
                }
                if let Some(path) = self.path(function) {
                    let path = self.scopes.builder.intern(&path);
                    return self.scopes.builder.expression(TypeExpr::Call(path));
                }
                self.member_type(function, true, budget)
            }
            "member_expression" => match self.path(node) {
                Some(path) => self.named(&path),
                None => self.member_type(node, false, budget),
            },
            "await_expression" | "parenthesized_expression" | "non_null_expression" => {
                match node.named_child(0) {
                    Some(inner) => self.type_within(inner, budget),
                    None => unknown,
                }
            }
            "as_expression" | "satisfies_expression" => {
                match (node.named_child(0), node.named_child(1)) {
                    (_, Some(written)) => {
                        let text = self.text(written);
                        self.scopes.written(text)
                    }
                    // `as const` names no type.
                    (Some(inner), None) => self.type_within(inner, budget),
                    (None, None) => unknown,
                }
            }
            "type_assertion" => match node
                .named_child(0)
                .and_then(|arguments| arguments.named_child(0))
            {
                Some(written) => {
                    let text = self.text(written);
                    self.scopes.written(text)
                }
                None => unknown,
            },
            "binary_expression" => {
                let operator = field(node, "operator").map(|operator| operator.kind());
                match operator {
                    Some("||" | "??") => {
                        self.either_type(field(node, "left"), field(node, "right"), budget)
                    }
                    Some("&&") => self.either_type(field(node, "right"), None, budget),
                    _ => unknown,
                }
            }
            "ternary_expression" => self.either_type(
                field(node, "consequence"),
                field(node, "alternative"),
                budget,
            ),
            "assignment_expression" => self.either_type(field(node, "right"), None, budget),
            _ => unknown,
        }
    }

    fn named(&mut self, path: &str) -> ExprId {
        let path = self.scopes.builder.intern(path);
        self.scopes.builder.expression(TypeExpr::Named(path))
    }

    fn member_type(&mut self, member: Node<'t>, called: bool, budget: &mut u8) -> ExprId {
        let parts = (member.kind() == "member_expression")
            .then(|| field(member, "object").zip(field(member, "property")))
            .flatten();
        let Some((object, property)) = parts else {
            return self.scopes.unknown;
        };
        let base = self.type_within(object, budget);
        let name = self.text(property);
        self.scopes.member_type(base, name, called)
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
        if !self.scopes.is_local(name) && name != "arguments" {
            self.scopes.refer(node, name, kind, Target::Bare, arguments);
        }
    }

    /// `object.name`. The object is read as an expression of its own.
    pub(super) fn member_access(
        &mut self,
        node: Node<'t>,
        kind: ReferenceKind,
        arguments: Option<u16>,
    ) {
        let Some((object, property)) = field(node, "object").zip(field(node, "property")) else {
            return self.queue_children(node);
        };
        self.queue(Some(object));
        let name = self.text(property);
        if let Some(path) = self.path(object) {
            self.scopes
                .refer(property, name, kind, Target::Path(&path), arguments);
        } else {
            let value = self.type_of(object);
            self.scopes
                .refer(property, name, kind, Target::Member(value), arguments);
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

    /// The target of a call, `new` or decorator.
    fn callee(&mut self, node: Node<'t>, kind: ReferenceKind, arguments: Option<u16>) {
        match node.kind() {
            "identifier" => self.refer_bare(node, kind, arguments),
            "member_expression" => self.member_access(node, kind, arguments),
            "super" => {
                if let Some(base) = self.scopes.context().base {
                    let path = self.scopes.builder.facts.name(base).to_owned();
                    self.refer_path(node, &path, ReferenceKind::Construct, arguments);
                }
            }
            _ => self.queue(Some(node)),
        }
    }

    /// `None` when a spread hides the count.
    fn argument_count(&self, arguments: Option<Node<'t>>) -> Option<u16> {
        let Some(arguments) = arguments else {
            return Some(0);
        };
        if arguments.kind() != "arguments" {
            return None;
        }
        let mut count = 0_u16;
        for argument in named_children(arguments) {
            match argument.kind() {
                "spread_element" => return None,
                "comment" => {}
                _ => count = count.saturating_add(1),
            }
        }
        Some(count)
    }

    pub(super) fn call(&mut self, node: Node<'t>) {
        if let Some(module) = self.module_source(node) {
            self.scopes.import(node, module.source, "", None);
            return;
        }
        let Some(function) = field(node, "function") else {
            return self.queue_children(node);
        };
        let arguments = field(node, "arguments");
        if arguments.is_some_and(|arguments| self.is_test_block(function, arguments)) {
            self.enter(Context {
                test: true,
                ..self.scopes.context()
            });
        }
        self.queue(arguments);
        self.queue(field(node, "type_arguments"));
        self.callee(
            function,
            ReferenceKind::Call,
            self.argument_count(arguments),
        );
    }

    /// `it(..)`, `describe.each(..)` and the like, called with a function.
    fn is_test_block(&self, function: Node<'t>, arguments: Node<'t>) -> bool {
        let root = if function.kind() == "member_expression" {
            field(function, "object")
        } else {
            Some(function)
        };
        root.is_some_and(|root| {
            root.kind() == "identifier" && TEST_BLOCKS.contains(&self.text(root))
        }) && arguments.kind() == "arguments"
            && named_children(arguments).into_iter().any(is_function)
    }

    pub(super) fn construct(&mut self, node: Node<'t>) {
        let arguments = field(node, "arguments");
        self.queue(arguments);
        self.queue(field(node, "type_arguments"));
        if let Some(constructor) = field(node, "constructor") {
            self.callee(
                constructor,
                ReferenceKind::Construct,
                self.argument_count(arguments),
            );
        }
    }

    pub(super) fn decorator(&mut self, node: Node<'t>) {
        let Some(expression) = node.named_child(0) else {
            return;
        };
        if expression.kind() != "call_expression" {
            return self.callee(expression, ReferenceKind::Macro, None);
        }
        let arguments = field(expression, "arguments");
        self.queue(arguments);
        if let Some(function) = field(expression, "function") {
            self.callee(
                function,
                ReferenceKind::Macro,
                self.argument_count(arguments),
            );
        }
    }

    pub(super) fn jsx_element(&mut self, node: Node<'t>) {
        let Some(name) = field(node, "name") else {
            return self.queue_children(node);
        };
        let mut children = named_children(node);
        children.retain(|child| *child != name);
        self.queue_all(children);
        match name.kind() {
            // Lowercase elements belong to the platform.
            "identifier"
                if self
                    .text(name)
                    .starts_with(|first: char| first.is_lowercase()) => {}
            "identifier" | "member_expression" => self.callee(name, ReferenceKind::Construct, None),
            _ => {}
        }
    }

    pub(super) fn assignment(&mut self, node: Node<'t>) {
        let Some((left, right)) = field(node, "left").zip(field(node, "right")) else {
            return self.queue_children(node);
        };
        if left.kind() == "member_expression"
            && (self.common_js_export(node, left, right)
                || self.member_definition(node, left, right))
        {
            return;
        }
        self.queue(Some(right));
        if left.kind() == "identifier" && self.scopes.is_local(self.text(left)) {
            let value = self.type_of(right);
            self.scopes.refine(self.text(left), value);
        } else {
            self.write(left);
        }
    }

    /// Something that is assigned to: a name, a property or a pattern of them.
    pub(super) fn write(&mut self, target: Node<'t>) {
        let pattern = self.pattern(target, self.scopes.unknown);
        self.queue_all(pattern.expressions);
        for leaf in pattern.leaves {
            match leaf.node.kind() {
                "identifier" | "shorthand_property_identifier_pattern" => {
                    self.refer_bare(leaf.node, ReferenceKind::Write, None);
                }
                "member_expression" => self.member_access(leaf.node, ReferenceKind::Write, None),
                _ => self.queue(Some(leaf.node)),
            }
        }
    }

    /// The name of a type, `name`, `module.name` or either with arguments.
    pub(super) fn type_name(&mut self, node: Node<'t>, kind: ReferenceKind) {
        match node.kind() {
            "generic_type" => {
                self.queue(field(node, "type_arguments"));
                if let Some(name) = field(node, "name") {
                    self.type_name(name, kind);
                }
            }
            "nested_type_identifier" => {
                if let Some((module, name)) = field(node, "module").zip(field(node, "name")) {
                    self.scopes.refer(
                        name,
                        self.text(name),
                        kind,
                        Target::Path(self.text(module)),
                        None,
                    );
                }
            }
            "type_identifier" => self.refer_bare(node, kind, None),
            _ => self.queue(Some(node)),
        }
    }
}
