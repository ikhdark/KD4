//! Finds the items that a macro call declares, such as the statics of `thread_local!`.

use tree_sitter::Node;

use super::Context;
use super::Walk;
use crate::extract::tree::end_line;
use crate::extract::tree::line;
use crate::facts::NameId;
use crate::facts::SIGNATURE_BYTES;
use crate::facts::Symbol;
use crate::facts::SymbolId;
use crate::facts::SymbolKind;
use crate::facts::Visibility;
use crate::facts::one_line;

fn children<'tree>(tree: Node<'tree>) -> Vec<Node<'tree>> {
    let mut cursor = tree.walk();
    tree.children(&mut cursor).collect()
}

fn is_group(node: Node<'_>, open: &str) -> bool {
    node.kind() == "token_tree" && node.child(0).is_some_and(|first| first.kind() == open)
}

impl<'s> Walk<'s, '_> {
    /// `tree` holds the arguments of a macro that is called where items stand.
    pub(super) fn macro_items(&mut self, tree: Node<'_>, context: &Context) {
        let tokens = children(tree);
        let kind = |index: usize| tokens.get(index).map_or("", |token| token.kind());
        // `status! { Name { A => "a", B => "b" } }` declares an enum with a text per variant.
        if let [_, name, group, ..] = tokens.as_slice()
            && name.kind() == "identifier"
            && is_group(*group, "{")
            && group.child(2).is_some_and(|arrow| arrow.kind() == "=>")
        {
            let id = self.macro_item(*name, *group, SymbolKind::Enum, Visibility::Public, None, context);
            self.macro_variants(*name, *group, id, context);
            return;
        }
        for (index, token) in tokens.iter().enumerate() {
            let item = match token.kind() {
                "enum" => SymbolKind::Enum,
                "struct" => SymbolKind::Struct,
                "static" => SymbolKind::Variable,
                "const" => SymbolKind::Constant,
                _ => continue,
            };
            let mut at = index + 1;
            if kind(at) == "mutable_specifier" {
                at += 1;
            }
            let Some(name) = tokens.get(at).copied().filter(|name| name.kind() == "identifier") else { continue };
            let visibility = if index > 0 && kind(index - 1) == "pub" {
                Visibility::Public
            } else if index > 1 && kind(index - 2) == "pub" && is_group(tokens[index - 1], "(") {
                Visibility::Package
            } else {
                Visibility::Private
            };
            let body = tokens.get(at + 1).copied().filter(|body| is_group(*body, "{"));
            let value_type = (kind(at + 1) == ":").then(|| self.token_type(&tokens, at + 2)).flatten();
            let id = self.macro_item(name, body.unwrap_or(name), item, visibility, value_type, context);
            match (item, body) {
                (SymbolKind::Enum, Some(body)) => self.macro_variants(name, body, id, context),
                (SymbolKind::Struct, Some(body)) => self.macro_fields(name, body, id, context),
                _ => {}
            }
        }
    }

    /// The type written from `start` up to the end of the field or the initial value.
    fn token_type(&mut self, tokens: &[Node<'_>], start: usize) -> Option<NameId> {
        let mut depth = 0;
        let mut end = start;
        while let Some(token) = tokens.get(end) {
            match token.kind() {
                "<" => depth += 1,
                ">" => depth -= 1,
                "," | "=" | ";" | "}" | ")" if depth == 0 => break,
                _ => {}
            }
            end += 1;
        }
        let last = end.checked_sub(1).filter(|last| *last >= start)?;
        let text = self.source.get(tokens[start].start_byte()..tokens[last].end_byte())?;
        Some(self.builder.intern(&one_line(text, SIGNATURE_BYTES)))
    }

    fn macro_item(
        &mut self,
        name: Node<'_>,
        last: Node<'_>,
        kind: SymbolKind,
        visibility: Visibility,
        value_type: Option<NameId>,
        context: &Context,
    ) -> SymbolId {
        let header = match kind {
            SymbolKind::Enum => "enum ",
            SymbolKind::Struct => "struct ",
            SymbolKind::Variable => "static ",
            SymbolKind::Constant => "const ",
            _ => "",
        };
        let written = self.text(name);
        let value = value_type.map_or(String::new(), |value| format!(": {}", self.builder.facts.name(value)));
        let symbol = Symbol {
            name: self.builder.intern(written),
            kind,
            owner: context.owner,
            implements: None,
            parent: context.scope,
            module: context.module,
            start_line: line(name),
            end_line: end_line(last),
            name_line: line(name),
            start_byte: name.start_byte() as u32,
            end_byte: last.end_byte() as u32,
            signature: one_line(&format!("{header}{written}{value}"), SIGNATURE_BYTES),
            doc: "".into(),
            arity: None,
            takes_receiver: false,
            value_type,
            visibility,
            test: context.test,
            entry: false,
        };
        self.builder.symbol(symbol)
    }

    fn members_of(&mut self, name: Node<'_>, id: SymbolId, context: &Context) -> Context {
        let owner = self.builder.intern(self.text(name));
        Context { owner: Some(owner), scope: Some(id), implements: None, ..*context }
    }

    fn macro_variants(&mut self, name: Node<'_>, body: Node<'_>, id: SymbolId, context: &Context) {
        let members = self.members_of(name, id, context);
        for name in leading_names(body) {
            self.macro_item(name, name, SymbolKind::Variant, Visibility::Public, None, &members);
        }
    }

    fn macro_fields(&mut self, name: Node<'_>, body: Node<'_>, id: SymbolId, context: &Context) {
        let members = self.members_of(name, id, context);
        let tokens = children(body);
        for (index, token) in tokens.iter().enumerate() {
            let named = token.kind() == "identifier" && tokens.get(index + 1).is_some_and(|next| next.kind() == ":");
            if named && starts_part(&tokens, index) {
                let value_type = self.token_type(&tokens, index + 2);
                self.macro_item(*token, *token, SymbolKind::Field, Visibility::Public, value_type, &members);
            }
        }
    }
}

/// Whether only a separator, attributes or a visibility stand in front of the token.
fn starts_part(tokens: &[Node<'_>], index: usize) -> bool {
    let mut before = index;
    while before > 0 {
        before -= 1;
        match tokens[before].kind() {
            "{" | "," => return true,
            "pub" | "#" | "line_comment" | "block_comment" => {}
            "token_tree" => {}
            _ => return false,
        }
    }
    false
}

/// The first name of every comma-separated part of a group.
fn leading_names<'tree>(body: Node<'tree>) -> Vec<Node<'tree>> {
    let tokens = children(body);
    let mut names = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        if token.kind() == "identifier" && starts_part(&tokens, index) {
            names.push(*token);
        }
    }
    names
}
