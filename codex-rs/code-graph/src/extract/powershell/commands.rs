//! Reads PowerShell commands: calls of functions, and the ones that load other scripts.

use tree_sitter::Node;

use super::Walker;
use super::expressions::unwrapped;
use crate::extract::tree::field;
use crate::extract::tree::lexical::Target;
use crate::extract::tree::named_children;
use crate::facts::ExprId;
use crate::facts::ReferenceKind;
use crate::facts::TypeExpr;

const SCRIPT_EXTENSIONS: [&str; 3] = [".ps1", ".psm1", ".psd1"];

/// Parenthesised paths are nested at most this deep.
const MAX_PATH_DEPTH: u8 = 4;

fn is_script(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    SCRIPT_EXTENSIONS
        .iter()
        .any(|extension| path.ends_with(extension))
}

impl<'t, 's> Walker<'t, 's, '_> {
    pub(super) fn command(&mut self, node: Node<'t>) {
        let Some(name) = field(node, "command_name") else {
            return self.queue_children(node);
        };
        let elements = field(node, "command_elements");
        let is_dot = named_children(node).first().is_some_and(|operator| {
            operator.kind() == "command_invokation_operator" && self.text(*operator) == "."
        });
        if let Some(path) = self.script_path(name).filter(|path| is_script(path)) {
            // `& ./script.ps1` runs the script without keeping its functions.
            if is_dot {
                self.scopes.import_all(node, &path, false);
            } else {
                self.scopes.import(node, &path, "", None);
            }
            return self.queue(elements);
        }
        let Some((name_node, text)) = self.command_name(name) else {
            return self.queue_children(node);
        };
        self.queue(elements);
        match text.to_ascii_lowercase().as_str() {
            "using" => {
                let arguments = self.arguments(node);
                if let [kind, path, ..] = arguments.as_slice()
                    && self.text(*kind).eq_ignore_ascii_case("module")
                    && let Some(path) = self.script_path(*path)
                {
                    self.scopes.import_all(node, &path, false);
                }
                return;
            }
            "import-module" | "ipmo" => {
                let path = self
                    .arguments(node)
                    .first()
                    .and_then(|argument| self.script_path(*argument));
                if let Some(path) = path {
                    self.scopes.import_all(node, &path, false);
                }
            }
            "new-object" => {
                if let Some(class) = self.arguments(node).first().copied() {
                    let text = self.literal(class).unwrap_or_default();
                    let (target, name) = match text.rsplit_once('.') {
                        Some((namespace, name)) => (Target::Path(namespace), name),
                        None => (Target::Bare, text),
                    };
                    self.scopes
                        .refer(class, name, ReferenceKind::Construct, target, None);
                }
            }
            _ => {}
        }
        // A program's path, or a range such as `1..3`, which the grammar takes for a command.
        if text.contains('/') || text.contains("..") || text.starts_with('.') {
            return;
        }
        // `Module\Get-Thing`
        let (target, name) = match text.rsplit_once('\\') {
            Some((module, name)) => (Target::Path(module), name),
            None => (Target::Bare, text),
        };
        self.scopes
            .refer(name_node, name, ReferenceKind::Call, target, None);
    }

    /// The name of a command when it is written out.
    fn command_name(&self, node: Node<'t>) -> Option<(Node<'t>, &'s str)> {
        let mut node = node;
        if node.kind() == "command_name_expr" {
            node = node.named_child(0)?;
        }
        if node.kind() == "path_command_name" {
            let token = node.named_child(0)?;
            let is_whole =
                node.named_child_count() == 1 && token.kind() == "path_command_name_token";
            return is_whole.then(|| (node, self.text(node)));
        }
        match node.kind() {
            "command_name" if node.named_child_count() == 0 => Some((node, self.text(node))),
            "string_literal" => Some((node, self.literal(node)?)),
            _ => None,
        }
    }

    /// The arguments of a command without the parameter names.
    fn arguments(&self, command: Node<'t>) -> Vec<Node<'t>> {
        let mut arguments = field(command, "command_elements")
            .map(named_children)
            .unwrap_or_default();
        arguments.retain(|part| {
            !matches!(
                part.kind(),
                "command_argument_sep" | "command_parameter" | "redirection"
            )
        });
        arguments.into_iter().map(unwrapped).collect()
    }

    /// The text of a bare word, or of a string that no value is put into.
    fn literal(&self, node: Node<'t>) -> Option<&'s str> {
        match node.kind() {
            "generic_token" => Some(self.text(node)),
            "string_literal" => {
                let inner = node.named_child(0);
                let is_plain = inner.is_none_or(|inner| {
                    matches!(
                        inner.kind(),
                        "expandable_string_literal" | "verbatim_string_characters"
                    ) && inner.named_child_count() == 0
                });
                is_plain.then(|| self.text(node).trim_matches(['"', '\'']))
            }
            _ => None,
        }
    }

    /// The path that an expression names, with `$PSScriptRoot` left as it is.
    pub(super) fn script_path(&self, node: Node<'t>) -> Option<String> {
        self.path_within(node, MAX_PATH_DEPTH)
    }

    fn path_within(&self, node: Node<'t>, depth: u8) -> Option<String> {
        let depth = depth.checked_sub(1)?;
        let mut node = unwrapped(node);
        while matches!(
            node.kind(),
            "command_name_expr" | "parenthesized_expression"
        ) {
            node = unwrapped(node.named_child(0)?);
        }
        if node.kind() == "path_command_name" && node.named_child_count() == 1 {
            node = node.named_child(0)?;
        }
        match node.kind() {
            "command_name" | "path_command_name" | "path_command_name_token" | "generic_token" => {
                Some(self.text(node).to_owned())
            }
            "string_literal" => {
                let text = self.text(node);
                let text = text.trim_matches(['"', '\'']);
                (!text.contains('\n')).then(|| text.to_owned())
            }
            "variable" => {
                let key = self.variable(node).key();
                if key == "psscriptroot" {
                    return Some("$PSScriptRoot".to_owned());
                }
                self.script_paths.get(&key).cloned()
            }
            "command" => {
                let name = field(node, "command_name")?;
                if !self.text(name).eq_ignore_ascii_case("Join-Path") {
                    return None;
                }
                let parts = self
                    .arguments(node)
                    .into_iter()
                    .map(|part| self.path_within(part, depth));
                let parts: Vec<String> = parts.collect::<Option<_>>()?;
                Some(parts.join("/"))
            }
            _ => None,
        }
    }

    /// What a command returns, as far as its name tells.
    pub(super) fn command_type(&mut self, node: Node<'t>) -> ExprId {
        let name = field(node, "command_name").and_then(|name| self.command_name(name));
        let Some((_, name)) = name else {
            return self.scopes.unknown;
        };
        if name.eq_ignore_ascii_case("New-Object") {
            let class = self
                .arguments(node)
                .first()
                .and_then(|class| self.literal(*class));
            return class.map_or(self.scopes.unknown, |class| self.scopes.written(class));
        }
        let name = self.scopes.builder.intern(name);
        self.scopes.builder.expression(TypeExpr::Call(name))
    }
}
