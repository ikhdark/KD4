//! Reads members of PowerShell values and types, and the types a file states for its expressions.

use tree_sitter::Node;

use super::Walker;
use crate::extract::tree::field;
use crate::extract::tree::lexical::Binding;
use crate::extract::tree::lexical::Target;
use crate::extract::tree::named_children;
use crate::facts::ExprId;
use crate::facts::ReferenceKind;
use crate::facts::TypeExpr;

/// Longest chain of members followed to find the type of one value.
const MAX_TYPE_DEPTH: u8 = 12;

/// The grammar wraps every value in one node per operator level. Those without an operator
/// stand for their only child.
pub(super) fn unwrapped(node: Node<'_>) -> Node<'_> {
    let mut node = node;
    while node.child_count() == 1
        && matches!(
            node.kind(),
            "pipeline"
                | "pipeline_chain"
                | "left_assignment_expression"
                | "logical_expression"
                | "bitwise_expression"
                | "comparison_expression"
                | "additive_expression"
                | "multiplicative_expression"
                | "format_expression"
                | "range_expression"
                | "array_literal_expression"
                | "unary_expression"
                | "argument_expression"
                | "logical_argument_expression"
                | "bitwise_argument_expression"
                | "comparison_argument_expression"
                | "additive_argument_expression"
                | "multiplicative_argument_expression"
                | "format_argument_expression"
                | "range_argument_expression"
                | "expression_with_unary_operator"
        )
        && let Some(inner) = node.named_child(0)
    {
        node = inner;
    }
    node
}

/// The value and the type of `[Type]value`.
pub(super) fn without_cast(node: Node<'_>) -> (Node<'_>, Option<Node<'_>>) {
    if node.kind() == "cast_expression"
        && let Some((literal, value)) = node.named_child(0).zip(node.named_child(1))
    {
        return (unwrapped(value), Some(literal));
    }
    (node, None)
}

impl<'t, 's> Walker<'t, 's, '_> {
    pub(super) fn type_of(&mut self, node: Node<'t>) -> ExprId {
        self.type_within(node, MAX_TYPE_DEPTH)
    }

    fn type_within(&mut self, node: Node<'t>, depth: u8) -> ExprId {
        let unknown = self.scopes.unknown;
        let Some(depth) = depth.checked_sub(1) else {
            return unknown;
        };
        let (node, cast) = without_cast(unwrapped(node));
        if let Some(literal) = cast {
            return self.scopes.written(self.type_text(literal));
        }
        match node.kind() {
            "parenthesized_expression" => match node.named_child(0) {
                Some(inner) => self.type_within(inner, depth),
                None => unknown,
            },
            "variable" => {
                let variable = self.variable(node);
                let key = variable.key();
                match self.scopes.lookup(&key) {
                    Some(Binding::Local(value)) => value,
                    _ if key == "this" && self.scopes.context().owner.is_some() => {
                        self.scopes.builder.expression(TypeExpr::Owner)
                    }
                    _ if variable.is_script() => {
                        let name = self.scopes.builder.intern(variable.name);
                        self.scopes.builder.expression(TypeExpr::Named(name))
                    }
                    _ => unknown,
                }
            }
            "invokation_expression" => match self.member(node) {
                Some((object, name)) if object.kind() == "type_literal" => {
                    let class = self.type_text(object);
                    if name.eq_ignore_ascii_case("new") {
                        return self.scopes.written(class);
                    }
                    let path = self.scopes.builder.intern(&format!("{class}::{name}"));
                    self.scopes.builder.expression(TypeExpr::Call(path))
                }
                Some((object, name)) => {
                    let base = self.type_within(object, depth);
                    self.scopes.member_type(base, name, true)
                }
                None => unknown,
            },
            "member_access" => match self.member(node) {
                Some((object, name)) if object.kind() == "type_literal" => {
                    let path = format!("{}::{name}", self.type_text(object));
                    let path = self.scopes.builder.intern(&path);
                    self.scopes.builder.expression(TypeExpr::Named(path))
                }
                Some((object, name)) => {
                    let base = self.type_within(object, depth);
                    self.scopes.member_type(base, name, false)
                }
                None => unknown,
            },
            "command" => self.command_type(node),
            _ => unknown,
        }
    }

    /// The object and the member name of `object.name` or `[Type]::name`.
    fn member(&self, node: Node<'t>) -> Option<(Node<'t>, &'s str)> {
        let object = node.named_child(0)?;
        let name = named_children(node)
            .into_iter()
            .find(|part| part.kind() == "member_name")?;
        let name = name
            .named_child(0)
            .filter(|name| name.kind() == "simple_name")?;
        Some((object, self.text(name)))
    }

    pub(super) fn member_access(&mut self, node: Node<'t>, kind: ReferenceKind) {
        self.refer_member(node, kind, None);
        self.queue_children(node);
    }

    pub(super) fn invocation(&mut self, node: Node<'t>) {
        let arguments = named_children(node)
            .into_iter()
            .find(|part| part.kind() == "argument_list");
        let count = arguments.map(|arguments| {
            let list = field(arguments, "argument_expression_list");
            list.map_or(0, |list| {
                u16::try_from(list.named_child_count()).unwrap_or(u16::MAX)
            })
        });
        self.refer_member(node, ReferenceKind::Call, count);
        let mut parts = named_children(node);
        // `[Type]::new()` has named its type by now, unless that has arguments of its own.
        parts.retain(|part| {
            part.kind() != "type_literal"
                || !self.is_construction(node)
                || self.type_text(*part).contains('[')
        });
        self.queue_all(parts);
    }

    fn is_construction(&self, invocation: Node<'t>) -> bool {
        self.member(invocation).is_some_and(|(object, name)| {
            object.kind() == "type_literal" && name.eq_ignore_ascii_case("new")
        })
    }

    fn refer_member(&mut self, node: Node<'t>, kind: ReferenceKind, arguments: Option<u16>) {
        let Some((object, name)) = self.member(node) else {
            return;
        };
        let at = named_children(node)
            .into_iter()
            .find(|part| part.kind() == "member_name")
            .unwrap_or(node);
        if object.kind() != "type_literal" {
            let value = self.type_of(object);
            self.scopes
                .refer(at, name, kind, Target::Member(value), arguments);
            return;
        }
        let class = self.type_text(object);
        if kind != ReferenceKind::Call || !self.is_construction(node) {
            self.scopes
                .refer(at, name, kind, Target::Path(class), arguments);
            return;
        }
        // `[Type]::new()` builds the type itself.
        let class = class.split('[').next().unwrap_or(class);
        let (target, name) = match class.rsplit_once('.') {
            Some((namespace, name)) => (Target::Path(namespace), name),
            None => (Target::Bare, class),
        };
        self.scopes
            .refer(object, name, ReferenceKind::Construct, target, arguments);
    }
}
