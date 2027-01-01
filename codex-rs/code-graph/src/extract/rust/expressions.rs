//! Walks Rust expressions: what they call, read, write and build, and the types they yield.

use tree_sitter::Node;

use super::Context;
use super::Walk;
use super::types::is_prelude;
use crate::extract::tree::field;
use crate::extract::tree::named_children;
use crate::facts::ExprId;
use crate::facts::ReferenceKind;
use crate::facts::TypeExpr;

/// Constructors that wrap a value the linker sees through.
const WRAPPERS: [&str; 12] = [
    "Some", "Ok", "Box::new", "Arc::new", "Arc::clone", "Rc::new", "Rc::clone", "Mutex::new", "RwLock::new",
    "std::sync::Arc::new", "std::sync::Arc::clone", "Box::pin",
];

/// Methods that hand the elements of their receiver to a closure.
const ELEMENT_CLOSURES: [&str; 20] = [
    "map", "for_each", "filter", "filter_map", "flat_map", "find", "find_map", "any", "all", "and_then",
    "is_some_and", "is_none_or", "map_or", "map_or_else", "inspect", "position", "take_while", "skip_while",
    "retain", "is_ok_and",
];

impl<'s> Walk<'s, '_> {
    /// Statements with their own local scope.
    pub(super) fn block(&mut self, node: Node<'_>, context: &Context) {
        let locals = self.locals.len();
        self.items(node, context);
        self.locals.truncate(locals);
    }

    pub(super) fn expression(&mut self, node: Node<'_>, context: &Context) {
        if self.depth >= super::MAX_DEPTH {
            return;
        }
        self.depth += 1;
        self.expression_kind(node, context);
        self.depth -= 1;
    }

    fn expression_kind(&mut self, node: Node<'_>, context: &Context) {
        match node.kind() {
            "block" => self.block(node, context),
            "call_expression" => self.call(node, context),
            "macro_invocation" => self.macro_invocation(node, context),
            "identifier" => {
                let name = self.text(node);
                if self.local(name).is_none() && !is_prelude(name) {
                    self.reference(ReferenceKind::Value, node, None, None, None, context);
                }
            }
            "scoped_identifier" => self.path_expression(node, ReferenceKind::Value, None, context),
            "generic_function" => {
                self.turbofish(node, context);
                if let Some(function) = field(node, "function") {
                    self.expression(function, context);
                }
            }
            "field_expression" => self.member(node, ReferenceKind::Field, None, context),
            "assignment_expression" | "compound_assignment_expr" => {
                let left = field(node, "left");
                if let Some(right) = field(node, "right") {
                    self.expression(right, context);
                }
                match left {
                    Some(left) if left.kind() == "field_expression" => {
                        self.member(left, ReferenceKind::Write, None, context);
                    }
                    Some(left) if left.kind() == "identifier" => {
                        if self.local(self.text(left)).is_none() {
                            self.reference(ReferenceKind::Write, left, None, None, None, context);
                        }
                    }
                    Some(left) => self.expression(left, context),
                    None => {}
                }
            }
            "struct_expression" => self.struct_expression(node, context),
            "let_declaration" => {
                let written = field(node, "type");
                let value = field(node, "value");
                if let Some(written) = written {
                    self.type_references(written, context);
                }
                for part in [value, field(node, "alternative")].into_iter().flatten() {
                    self.expression(part, context);
                }
                let bound = match written {
                    Some(written) => {
                        let name = self.type_name(written);
                        Some(self.builder.expression(TypeExpr::Written(name)))
                    }
                    None => value.and_then(|value| self.type_of(value)),
                };
                if let Some(pattern) = field(node, "pattern") {
                    self.bind_pattern(pattern, bound, context);
                }
            }
            "let_condition" => {
                let value = field(node, "value");
                if let Some(value) = value {
                    self.expression(value, context);
                }
                let bound = value.and_then(|value| self.type_of(value));
                if let Some(pattern) = field(node, "pattern") {
                    self.bind_pattern(pattern, bound, context);
                }
            }
            // Names bound by the condition live until the end of the branch.
            "if_expression" | "while_expression" => {
                let locals = self.locals.len();
                let alternative = field(node, "alternative");
                for child in named_children(node) {
                    if Some(child) != alternative {
                        self.expression(child, context);
                    }
                }
                self.locals.truncate(locals);
                if let Some(alternative) = alternative {
                    self.expression(alternative, context);
                }
            }
            "match_expression" => {
                let value = field(node, "value");
                if let Some(value) = value {
                    self.expression(value, context);
                }
                let bound = value.and_then(|value| self.type_of(value));
                for arm in field(node, "body").map(named_children).unwrap_or_default() {
                    let locals = self.locals.len();
                    if let Some(pattern) = field(arm, "pattern") {
                        self.bind_pattern(pattern, bound, context);
                    }
                    if let Some(value) = field(arm, "value") {
                        self.expression(value, context);
                    }
                    self.locals.truncate(locals);
                }
            }
            "for_expression" => {
                let value = field(node, "value");
                if let Some(value) = value {
                    self.expression(value, context);
                }
                let bound = value.and_then(|value| self.type_of(value));
                let bound = self.inside(bound);
                let locals = self.locals.len();
                if let Some(pattern) = field(node, "pattern") {
                    self.bind_pattern(pattern, bound, context);
                }
                if let Some(body) = field(node, "body") {
                    self.expression(body, context);
                }
                self.locals.truncate(locals);
            }
            "closure_expression" => self.closure(node, None, context),
            "type_cast_expression" => {
                if let Some(value) = field(node, "value") {
                    self.expression(value, context);
                }
                if let Some(written) = field(node, "type") {
                    self.type_references(written, context);
                }
            }
            "type_arguments" | "generic_type" | "type_identifier" | "scoped_type_identifier" => {
                self.type_references(node, context);
            }
            "token_tree" => self.tokens(node, context),
            "line_comment" | "block_comment" | "string_literal" | "raw_string_literal" | "char_literal"
            | "integer_literal" | "float_literal" | "boolean_literal" | "label" | "lifetime" | "self"
            | "mutable_specifier" | "field_identifier" => {}
            _ => self.items(node, context),
        }
    }

    fn turbofish(&mut self, node: Node<'_>, context: &Context) {
        if let Some(arguments) = field(node, "type_arguments") {
            self.type_references(arguments, context);
        }
    }

    fn call(&mut self, node: Node<'_>, context: &Context) {
        let arguments = field(node, "arguments").map(named_children).unwrap_or_default();
        let arguments: Vec<_> = arguments
            .into_iter()
            .filter(|argument| !matches!(argument.kind(), "line_comment" | "block_comment" | "attribute_item"))
            .collect();
        let Some(mut function) = field(node, "function") else { return };
        if function.kind() == "generic_function" {
            self.turbofish(function, context);
            let Some(inner) = field(function, "function") else { return };
            function = inner;
        }
        let mut element = None;
        match function.kind() {
            "identifier" => {
                let name = self.text(function);
                if self.local(name).is_none() && !is_prelude(name) {
                    self.reference(ReferenceKind::Call, function, None, None, Some(arguments.len()), context);
                }
            }
            "scoped_identifier" => {
                self.path_expression(function, ReferenceKind::Call, Some(arguments.len()), context);
            }
            "field_expression" => {
                self.member(function, ReferenceKind::Call, Some(arguments.len()), context);
                let hands_elements = field(function, "field")
                    .is_some_and(|name| ELEMENT_CLOSURES.contains(&self.text(name)));
                if hands_elements {
                    let value = field(function, "value").and_then(|value| self.type_of(value));
                    element = self.inside(value);
                }
            }
            _ => self.expression(function, context),
        }
        for argument in arguments {
            if argument.kind() == "closure_expression" {
                self.closure(argument, element, context);
            } else {
                self.expression(argument, context);
            }
        }
    }

    fn closure(&mut self, node: Node<'_>, element: Option<ExprId>, context: &Context) {
        let locals = self.locals.len();
        let parameters = field(node, "parameters").map(named_children).unwrap_or_default();
        let single = parameters.len() == 1;
        for parameter in parameters {
            match (field(parameter, "pattern"), field(parameter, "type")) {
                (Some(pattern), Some(written)) => {
                    self.type_references(written, context);
                    let name = self.type_name(written);
                    let value = self.builder.expression(TypeExpr::Written(name));
                    self.bind_pattern(pattern, Some(value), context);
                }
                _ => self.bind_pattern(parameter, element.filter(|_| single), context),
            }
        }
        if let Some(written) = field(node, "return_type") {
            self.type_references(written, context);
        }
        if let Some(body) = field(node, "body") {
            self.expression(body, context);
        }
        self.locals.truncate(locals);
    }

    /// `value.name`, as a call when `arguments` is given.
    fn member(&mut self, node: Node<'_>, kind: ReferenceKind, arguments: Option<usize>, context: &Context) {
        let Some(value) = field(node, "value") else { return };
        self.expression(value, context);
        let receiver = self.type_of(value).unwrap_or_else(|| self.unknown());
        if let Some(name) = field(node, "field") {
            self.reference(kind, name, None, Some(receiver), arguments, context);
        }
    }

    /// `a::b::name`, as a call when `arguments` is given.
    pub(super) fn path_expression(
        &mut self,
        node: Node<'_>,
        kind: ReferenceKind,
        arguments: Option<usize>,
        context: &Context,
    ) {
        let (name, qualifier) = self.path_parts(node);
        self.reference(kind, name, qualifier, None, arguments, context);
        // `Type::<T>::name` and `<T as Trait>::name` also use those types.
        if let Some(path) = field(node, "path").filter(|path| !matches!(path.kind(), "scoped_identifier" | "identifier")) {
            self.type_references(path, context);
        }
    }

    fn struct_expression(&mut self, node: Node<'_>, context: &Context) {
        let Some(written) = field(node, "name") else { return };
        let mut path = written;
        while path.kind().starts_with("generic_type") {
            self.turbofish(path, context);
            let Some(inner) = field(path, "type") else { break };
            path = inner;
        }
        // `Self { .. }` names the type through its impl, which the linker follows too.
        {
            let (name, qualifier) = self.path_parts(path);
            let parts = field(node, "body").map(named_children).unwrap_or_default();
            let has_base = parts.iter().any(|part| part.kind() == "base_field_initializer");
            let fields = parts.iter().filter(|part| part.kind().ends_with("field_initializer")).count();
            self.reference(ReferenceKind::Construct, name, qualifier, None, (!has_base).then_some(fields), context);
        }
        let type_name = self.type_path(path);
        let receiver = self.builder.expression(TypeExpr::Written(type_name));
        for initializer in field(node, "body").map(named_children).unwrap_or_default() {
            match initializer.kind() {
                "field_initializer" => {
                    if let Some(name) = field(initializer, "field").or_else(|| field(initializer, "name")) {
                        self.reference(ReferenceKind::Write, name, None, Some(receiver), None, context);
                    }
                    if let Some(value) = field(initializer, "value") {
                        self.expression(value, context);
                    }
                }
                "shorthand_field_initializer" => {
                    if let Some(name) = named_children(initializer).into_iter().find(|child| child.kind() == "identifier") {
                        self.reference(ReferenceKind::Write, name, None, Some(receiver), None, context);
                        self.expression(name, context);
                    }
                }
                "base_field_initializer" => self.items(initializer, context),
                _ => {}
            }
        }
    }

    pub(super) fn macro_invocation(&mut self, node: Node<'_>, context: &Context) {
        let outer = self.in_pattern;
        if let Some(name) = field(node, "macro") {
            let (name, qualifier) = self.path_parts(name);
            self.in_pattern = self.text(name).ends_with("matches");
            self.reference(ReferenceKind::Macro, name, qualifier, None, None, context);
        }
        for child in named_children(node) {
            if child.kind() == "token_tree" {
                self.tokens(child, context);
            }
        }
        self.in_pattern = outer;
    }

    /// The type of an expression, without looking beyond this file.
    pub(super) fn type_of(&mut self, node: Node<'_>) -> Option<ExprId> {
        if self.depth >= super::MAX_DEPTH {
            return None;
        }
        self.depth += 1;
        let found = self.type_of_kind(node);
        self.depth -= 1;
        found
    }

    fn type_of_kind(&mut self, node: Node<'_>) -> Option<ExprId> {
        match node.kind() {
            "self" => Some(self.builder.expression(TypeExpr::Owner)),
            "identifier" => {
                let name = self.text(node);
                if let Some(local) = self.local(name) {
                    return Some(local);
                }
                let name = self.builder.intern(name);
                Some(self.builder.expression(TypeExpr::Named(name)))
            }
            "scoped_identifier" => {
                let path = self.path_text(node);
                Some(self.builder.expression(TypeExpr::Named(path)))
            }
            "struct_expression" => {
                let name = self.type_path(field(node, "name")?);
                Some(self.builder.expression(TypeExpr::Written(name)))
            }
            "field_expression" => {
                let base = self.type_of(field(node, "value")?)?;
                let name = self.builder.intern(self.text(field(node, "field")?));
                Some(self.builder.expression(TypeExpr::Field(base, name)))
            }
            "call_expression" => {
                let mut function = field(node, "function")?;
                if function.kind() == "generic_function" {
                    function = field(function, "function")?;
                }
                match function.kind() {
                    "field_expression" => {
                        let base = self.type_of(field(function, "value")?)?;
                        let name = self.builder.intern(self.text(field(function, "field")?));
                        Some(self.builder.expression(TypeExpr::Method(base, name)))
                    }
                    "identifier" | "scoped_identifier" => {
                        if WRAPPERS.contains(&self.text(function)) {
                            return self.type_of(field(node, "arguments")?.named_child(0)?);
                        }
                        let path = self.path_text(function);
                        Some(self.builder.expression(TypeExpr::Call(path)))
                    }
                    _ => None,
                }
            }
            "type_cast_expression" => {
                let name = self.type_name(field(node, "type")?);
                Some(self.builder.expression(TypeExpr::Written(name)))
            }
            "reference_expression" => self.type_of(field(node, "value")?),
            "match_expression" => {
                let arm = field(node, "body")?.named_child(0)?;
                self.type_of(field(arm, "value")?)
            }
            "try_expression" | "index_expression" => {
                let value = self.type_of(node.named_child(0)?);
                self.inside(value)
            }
            "await_expression" | "parenthesized_expression" | "unary_expression" => {
                self.type_of(node.named_child(0)?)
            }
            "block" | "unsafe_block" => {
                let last = node.named_child(u32::try_from(node.named_child_count()).ok()?.checked_sub(1)?)?;
                self.type_of(last)
            }
            "if_expression" => self.type_of(field(node, "consequence")?),
            _ => None,
        }
    }

    /// A path with its qualifier reduced to the bare type.
    fn path_text(&mut self, node: Node<'_>) -> crate::facts::NameId {
        let (name, qualifier) = self.path_parts(node);
        let name = self.text(name);
        match qualifier {
            Some(qualifier) => {
                let path = format!("{}::{name}", self.builder.facts.name(qualifier));
                self.builder.intern(&path)
            }
            None => self.builder.intern(name),
        }
    }
}
