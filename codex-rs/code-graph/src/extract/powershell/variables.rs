//! Reads PowerShell variables: their scopes, script-wide ones and functions used as values.

use std::collections::HashSet;

use tree_sitter::Node;

use super::Step;
use super::Walker;
use crate::extract::tree::lexical::Context;
use crate::extract::tree::lexical::Definition;
use crate::extract::tree::lexical::Target;
use crate::facts::ExprId;
use crate::facts::ReferenceKind;
use crate::facts::SymbolKind;
use crate::facts::Visibility;

/// `$name`, `$scope:name` or either in braces.
pub(super) struct Variable<'s> {
    scope: Option<&'s str>,
    pub(super) name: &'s str,
}

impl Variable<'_> {
    /// Variable names ignore case.
    pub(super) fn key(&self) -> String {
        self.name.to_lowercase()
    }

    fn has_scope(&self, scope: &str) -> bool {
        self.scope
            .is_some_and(|written| written.eq_ignore_ascii_case(scope))
    }

    pub(super) fn is_script(&self) -> bool {
        self.has_scope("script") || self.has_scope("global")
    }
}

fn is_name_character(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// Lowercase names that a source reaches through `$script:` or `$global:`.
pub(super) fn script_names(source: &str) -> HashSet<String> {
    let mut names = HashSet::new();
    for position in memchr::memchr_iter(b':', source.as_bytes()) {
        let (before, after) = (&source.as_bytes()[..position], &source[position + 1..]);
        let is_script = [&b"script"[..], b"global"].into_iter().any(|scope| {
            before.len() > scope.len()
                && before[before.len() - scope.len()..].eq_ignore_ascii_case(scope)
        });
        if is_script {
            let end = after
                .find(|ch| !is_name_character(ch))
                .unwrap_or(after.len());
            names.insert(after[..end].to_lowercase());
        }
    }
    names
}

impl<'t, 's> Walker<'t, 's, '_> {
    pub(super) fn variable(&self, node: Node<'t>) -> Variable<'s> {
        let text = self.text(node).trim_start_matches(['$', '@']);
        let text = text
            .strip_prefix('{')
            .and_then(|text| text.strip_suffix('}'))
            .unwrap_or(text);
        match text.split_once(':') {
            Some((scope, name)) => Variable {
                scope: Some(scope),
                name,
            },
            None => Variable {
                scope: None,
                name: text,
            },
        }
    }

    /// Only script-wide variables and `${function:Name}` are facts.
    pub(super) fn read_variable(&mut self, node: Node<'t>) {
        let variable = self.variable(node);
        if variable.is_script() {
            self.scopes.refer(
                node,
                variable.name,
                ReferenceKind::Value,
                Target::Bare,
                None,
            );
        } else if variable.has_scope("function") {
            // The grammar ends `$function:Get-Name` at the dash.
            let start = node.end_byte() - variable.name.len().min(node.end_byte());
            let braced = self.text(node).ends_with('}');
            let rest = self.scopes.source.get(start..).unwrap_or_default();
            let end = rest
                .find(|ch| !is_name_character(ch) && ch != '-')
                .unwrap_or(rest.len());
            let name = if braced { variable.name } else { &rest[..end] };
            self.scopes
                .refer(node, name, ReferenceKind::Value, Target::Bare, None);
        }
    }

    pub(super) fn assign_variable(
        &mut self,
        statement: Node<'t>,
        target: Node<'t>,
        known: ExprId,
        value: Option<Node<'t>>,
    ) {
        let variable = self.variable(target);
        let key = variable.key();
        if let Some(path) = value.and_then(|value| self.script_path(value)) {
            self.script_paths.insert(key.clone(), path);
        }
        let context = self.scopes.context();
        let at_top = !context.local;
        let is_script = variable.is_script() || (at_top && self.script_names.contains(&key));
        self.steps.push(Step::Bind {
            name: key.clone(),
            value: known,
        });
        if !is_script {
            return self.queue(value);
        }
        if let Some(&symbol) = self.script_symbols.get(&key) {
            if variable.is_script() {
                self.scopes.refer(
                    target,
                    variable.name,
                    ReferenceKind::Write,
                    Target::Bare,
                    None,
                );
            }
            if at_top {
                self.enter(Context {
                    symbol: Some(symbol),
                    local: true,
                    ..context
                });
            }
            return self.queue(value);
        }
        let symbol = self.scopes.define(Definition {
            visibility: Visibility::Public,
            value_type: self.scopes.written_name(known),
            ..Definition::new(variable.name, target, SymbolKind::Variable, statement)
        });
        self.script_symbols.insert(key, symbol);
        if at_top {
            self.enter(Context {
                symbol: Some(symbol),
                local: true,
                ..context
            });
        }
        self.queue(value);
    }
}
