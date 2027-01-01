//! Reads calls and paths out of macro arguments, which the parser leaves as plain tokens.

use tree_sitter::Node;

use super::Context;
use super::Walk;
use super::types::is_prelude;
use crate::facts::ExprId;
use crate::facts::NameId;
use crate::facts::Reference;
use crate::facts::ReferenceKind;
use crate::facts::TypeExpr;

fn opens_call(node: Node<'_>) -> bool {
    node.kind() == "token_tree" && node.child(0).is_some_and(|open| open.kind() == "(")
}

fn is_name(node: Node<'_>) -> bool {
    matches!(node.kind(), "identifier" | "self" | "super" | "crate" | "type_identifier")
}

/// Commas at the top level decide the count; a trailing one adds nothing.
fn argument_count(tokens: Node<'_>) -> usize {
    let mut cursor = tokens.walk();
    let mut count = 0;
    let mut pending = false;
    for token in tokens.children(&mut cursor).skip(1) {
        match token.kind() {
            "," => {
                count += usize::from(pending);
                pending = false;
            }
            ")" => {}
            _ => pending = true,
        }
    }
    count + usize::from(pending)
}

impl Walk<'_, '_> {
    pub(super) fn tokens(&mut self, tree: Node<'_>, context: &Context) {
        if self.depth >= super::MAX_DEPTH {
            return;
        }
        self.depth += 1;
        let mut cursor = tree.walk();
        let tokens: Vec<_> = tree.children(&mut cursor).collect();
        let kind = |index: usize| tokens.get(index).map_or("", |token: &Node<'_>| token.kind());
        let mut index = 0;
        while index < tokens.len() {
            let token = tokens[index];
            if matches!(token.kind(), "token_tree" | "token_repetition") {
                self.tokens(token, context);
                index += 1;
                continue;
            }
            if !is_name(token) {
                if matches!(token.kind(), "string_literal" | "raw_string_literal") {
                    self.captured_constants(token, context);
                }
                index += 1;
                continue;
            }
            // Gather `a::b::c`, then decide from what stands on either side.
            let after_dot = index > 0 && kind(index - 1) == ".";
            let first = index;
            while kind(index + 1) == "::" && tokens.get(index + 2).copied().is_some_and(is_name) {
                index += 2;
            }
            let last = tokens[index];
            let qualifier = (index > first).then(|| {
                let path = &self.source[tokens[first].start_byte()..tokens[index - 2].end_byte()];
                let path: String = path.split_whitespace().collect();
                self.builder.intern(&path)
            });
            let receiver = after_dot.then(|| self.token_receiver(&tokens, first));
            // A turbofish sits between the name and its arguments.
            let mut next = index + 1;
            if kind(next) == "::" && kind(next + 1) == "<" {
                while next < tokens.len() && !matches!(kind(next), "token_tree" | "," | ";") {
                    next += 1;
                }
            }
            let call = tokens.get(next).copied().filter(|next| opens_call(*next));
            let fields = tokens.get(index + 1).copied().filter(|next| {
                next.kind() == "token_tree" && next.child(0).is_some_and(|open| open.kind() == "{")
            });
            if let Some(fields) = fields.filter(|_| !after_dot && self.text(last).starts_with(char::is_uppercase)) {
                self.token_literal(last, qualifier, fields, context);
                index += 1;
                continue;
            }
            // `.map(convert)` passes a function; other lone words can be macro syntax.
            let passed = matches!(kind(first.wrapping_sub(1)), "(" | "," | "=") && matches!(kind(index + 1), ")" | ",");
            let macro_call = kind(index + 1) == "!";
            self.token_reference(last, qualifier, receiver, call, macro_call, passed, context);
            index += 1;
        }
        self.depth -= 1;
    }

    /// `Type { field: value, other }` inside macro arguments.
    fn token_literal(&mut self, name: Node<'_>, qualifier: Option<NameId>, body: Node<'_>, context: &Context) {
        let mut cursor = body.walk();
        let tokens: Vec<_> = body.children(&mut cursor).collect();
        let owner = match qualifier {
            Some(qualifier) => format!("{}::{}", self.builder.facts.name(qualifier), self.text(name)),
            None => self.text(name).to_owned(),
        };
        let owner = self.builder.intern(&owner);
        let owner = self.builder.expression(TypeExpr::Written(owner));
        let pattern = self.in_pattern;
        let mut fields = Vec::new();
        for (index, token) in tokens.iter().enumerate() {
            let starts = index > 0 && matches!(tokens[index - 1].kind(), "{" | ",");
            let ends = tokens.get(index + 1).is_some_and(|next| matches!(next.kind(), ":" | "," | "}"));
            if token.kind() == "identifier" && starts && ends {
                fields.push(*token);
            }
        }
        // A base value or a macro variable stands for fields that are not written here.
        let open = tokens
            .iter()
            .any(|token| matches!(token.kind(), ".." | "token_repetition" | "token_repetition_pattern" | "metavariable"));
        let (kind, count) = if pattern {
            (ReferenceKind::Value, None)
        } else {
            (ReferenceKind::Construct, (!open).then_some(fields.len()))
        };
        self.reference(kind, name, qualifier, None, count, context);
        let access = if pattern { ReferenceKind::Field } else { ReferenceKind::Write };
        for field in fields {
            self.reference(access, field, None, Some(owner), None, context);
        }
    }

    /// `"{MAX_BYTES} bytes"` reads the constant. Captured locals are no uses of symbols.
    fn captured_constants(&mut self, literal: Node<'_>, context: &Context) {
        let text = self.text(literal);
        let mut line = literal.start_position().row as u32 + 1;
        let mut line_start = 0;
        for (index, _) in text.match_indices(['{', '\n']) {
            if text[index..].starts_with('\n') {
                line += 1;
                line_start = index + 1;
                continue;
            }
            let rest = &text[index + 1..];
            let end = rest.find(|ch: char| !(ch.is_alphanumeric() || ch == '_')).unwrap_or(rest.len());
            let mut name = &rest[..end];
            if !name.starts_with(char::is_uppercase) || !rest[end..].starts_with(['}', ':']) {
                // `{:<WIDTH$}` reads the constant for its width.
                let inner = &rest[..rest.find('}').unwrap_or(rest.len())];
                let Some(width) = inner.strip_suffix('$').filter(|inner| inner.contains(':')) else { continue };
                let start = width.rfind(|ch: char| !(ch.is_alphanumeric() || ch == '_')).map_or(0, |at| at + 1);
                name = &width[start..];
                if !name.starts_with(char::is_uppercase) {
                    continue;
                }
            }
            let first_line = line == literal.start_position().row as u32 + 1;
            let offset = if first_line { literal.start_position().column } else { 0 };
            let name = self.builder.intern(name);
            self.builder.facts.references.push(Reference {
                name,
                qualifier: None,
                receiver: None,
                kind: ReferenceKind::Value,
                arguments: None,
                scope: context.scope,
                line,
                column: (offset + index + 2 - line_start) as u32,
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn token_reference(
        &mut self,
        last: Node<'_>,
        qualifier: Option<NameId>,
        receiver: Option<ExprId>,
        call: Option<Node<'_>>,
        macro_call: bool,
        passed: bool,
        context: &Context,
    ) {
        if last.kind() == "self" {
            return;
        }
        let name = self.text(last);
        let bare = qualifier.is_none() && receiver.is_none();
        if bare && (self.local(name).is_some() || is_prelude(name)) {
            return;
        }
        let arguments = call.map(argument_count);
        let kind = if macro_call {
            ReferenceKind::Macro
        } else if call.is_some() {
            ReferenceKind::Call
        } else if receiver.is_some() {
            ReferenceKind::Field
        } else if bare && !passed && !name.starts_with(char::is_uppercase) {
            return;
        } else {
            ReferenceKind::Value
        };
        self.reference(kind, last, qualifier, receiver, arguments, context);
    }

    /// `self.a.name` and `local.name` are known; anything longer is not.
    fn token_receiver(&mut self, tokens: &[Node<'_>], name: usize) -> ExprId {
        let mut path = Vec::new();
        let mut index = name - 1;
        while index > 0 && tokens[index].kind() == "." && is_name(tokens[index - 1]) {
            path.push(tokens[index - 1]);
            if index < 2 || tokens[index - 2].kind() != "." {
                if index >= 2 && tokens[index - 2].kind() == "::" {
                    path.clear();
                }
                break;
            }
            index -= 2;
        }
        let Some(root) = path.pop() else { return self.unknown() };
        // The chain starts with a call or an index that is not followed here.
        if tokens.get(index.wrapping_sub(1)).copied() != Some(root) {
            return self.unknown();
        }
        let mut value = if root.kind() == "self" {
            self.builder.expression(TypeExpr::Owner)
        } else {
            match self.local(self.text(root)) {
                Some(local) => local,
                None => return self.unknown(),
            }
        };
        for member in path.into_iter().rev() {
            let member = self.builder.intern(self.text(member));
            value = self.builder.expression(TypeExpr::Field(value, member));
        }
        value
    }
}
