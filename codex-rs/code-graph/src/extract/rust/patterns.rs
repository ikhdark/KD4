//! Binds the local variables of Rust patterns to what is known about their types.

use tree_sitter::Node;

use super::Context;
use super::Walk;
use crate::extract::tree::field;
use crate::extract::tree::named_children;
use crate::facts::ExprId;
use crate::facts::ReferenceKind;
use crate::facts::TypeExpr;

/// Variants whose payload stands for the whole value, as the linker sees through them.
const TRANSPARENT: [&str; 2] = ["Some", "Ok"];

impl<'s> Walk<'s, '_> {
    pub(super) fn unknown(&mut self) -> ExprId {
        let empty = self.builder.intern("");
        self.builder.expression(TypeExpr::Written(empty))
    }

    /// The value inside one container: what `?`, `Some(x)` or a loop hands out.
    pub(super) fn inside(&mut self, value: Option<ExprId>) -> Option<ExprId> {
        let unwrap = self.builder.intern("unwrap");
        value.map(|value| self.builder.expression(TypeExpr::Method(value, unwrap)))
    }

    pub(super) fn bind(&mut self, name: &'s str, value: Option<ExprId>) {
        let value = value.unwrap_or_else(|| self.unknown());
        self.locals.push((name.strip_prefix("r#").unwrap_or(name), value));
    }

    pub(super) fn local(&self, name: &str) -> Option<ExprId> {
        self.locals.iter().rev().find(|(local, _)| *local == name).map(|(_, value)| *value)
    }

    pub(super) fn bind_pattern(&mut self, pattern: Node<'_>, value: Option<ExprId>, context: &Context) {
        if self.depth >= super::MAX_DEPTH {
            return;
        }
        self.depth += 1;
        match pattern.kind() {
            "identifier" => {
                let name = self.text(pattern);
                // A capitalised name matches a constant or a unit variant.
                if name.starts_with(char::is_uppercase) {
                    self.pattern_path(pattern, context);
                } else {
                    self.bind(name, value);
                }
            }
            "shorthand_field_identifier" => self.bind(self.text(pattern), value),
            "scoped_identifier" => self.pattern_path(pattern, context),
            "mut_pattern" | "ref_pattern" | "reference_pattern" | "match_pattern" | "parenthesized_pattern" => {
                let condition = field(pattern, "condition");
                for child in named_children(pattern) {
                    if Some(child) != condition && child.kind() != "mutable_specifier" {
                        self.bind_pattern(child, value, context);
                    }
                }
                if let Some(condition) = condition {
                    self.expression(condition, context);
                }
            }
            "captured_pattern" => {
                let parts = named_children(pattern);
                if let Some(name) = parts.first() {
                    self.bind(self.text(*name), value);
                }
                if let Some(inner) = parts.get(1) {
                    self.bind_pattern(*inner, value, context);
                }
            }
            "tuple_struct_pattern" => {
                let variant = field(pattern, "type");
                let transparent = variant.is_some_and(|name| TRANSPARENT.contains(&self.text(name)));
                if let Some(variant) = variant.filter(|_| !transparent) {
                    self.pattern_path(variant, context);
                }
                let owner = variant.filter(|_| !transparent).map(|variant| {
                    let name = self.type_path(variant);
                    self.builder.expression(TypeExpr::Written(name))
                });
                let parts = named_children(pattern).into_iter().filter(|child| Some(*child) != variant);
                for (position, child) in parts.enumerate() {
                    let value = match owner {
                        Some(owner) => {
                            let position = self.builder.intern(&position.to_string());
                            Some(self.builder.expression(TypeExpr::Field(owner, position)))
                        }
                        None => self.inside(value),
                    };
                    self.bind_pattern(child, value, context);
                }
            }
            "struct_pattern" => {
                let written = field(pattern, "type");
                let owner = written.map(|written| {
                    self.pattern_path(written, context);
                    let name = self.type_path(written);
                    self.builder.expression(TypeExpr::Written(name))
                });
                for child in named_children(pattern) {
                    if child.kind() == "field_pattern" {
                        self.field_pattern(child, owner, context);
                    }
                }
            }
            "let_condition" | "let_chain" => self.expression(pattern, context),
            "macro_invocation" => self.macro_invocation(pattern, context),
            _ => {
                for child in named_children(pattern) {
                    self.bind_pattern(child, None, context);
                }
            }
        }
        self.depth -= 1;
    }

    fn field_pattern(&mut self, node: Node<'_>, owner: Option<ExprId>, context: &Context) {
        let Some(name) = field(node, "name") else { return };
        self.reference(ReferenceKind::Field, name, None, owner, None, context);
        let id = self.builder.intern(self.text(name));
        let value = owner.map(|owner| self.builder.expression(TypeExpr::Field(owner, id)));
        match field(node, "pattern") {
            Some(inner) => self.bind_pattern(inner, value, context),
            None => self.bind(self.text(name), value),
        }
    }

    /// A constant, variant or struct named by a pattern.
    fn pattern_path(&mut self, node: Node<'_>, context: &Context) {
        if !super::types::is_prelude(self.text(node)) {
            let (name, qualifier) = self.path_parts(node);
            self.reference(ReferenceKind::Value, name, qualifier, None, None, context);
        }
    }
}
