//! Rust item prefixes and module directory candidates derived from source syntax.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

pub(super) enum ModulePath {
    Conventional,
    Explicit(String),
    Unknown,
}

#[derive(Default)]
pub(super) struct RustPrefix {
    pub(super) start: Option<(usize, usize)>,
    pub(super) test_attribute: bool,
    pub(super) parameterized_test: bool,
    pub(super) test_cfg: bool,
    pub(super) path: Option<ModulePath>,
    pub(super) conditional_path: bool,
}

impl RustPrefix {
    /// Returns true for named siblings that do not end the prefix run.
    pub(super) fn observe(&mut self, node: tree_sitter::Node<'_>, source: &str, deadline: Instant) -> Option<bool> {
        match node.kind() {
            "attribute_item" => {
                self.start.get_or_insert_with(|| (node.start_byte(), node.start_position().row + 1));
                if let Some(attribute) = node.named_child(0)
                    && let Some(path_node) = attribute.named_child(0)
                {
                    let path = &source[path_node.byte_range()];
                    self.test_attribute |= path.rsplit("::").next() == Some("test");
                    // Known test syntax, not expansion or proof of imported identity.
                    self.parameterized_test |=
                        !node.has_error() && matches!(path, "test_case" | "test_case::test_case");
                    match path {
                        "cfg" => {
                            // The argument grammar handles comments and whitespace;
                            // compound predicates are not unconditionally test-only.
                            if let Some(arguments) = attribute.child_by_field_name("arguments") {
                                let mut cursor = arguments.walk();
                                let mut tokens = arguments.children(&mut cursor)
                                    .filter(|token| !is_rust_comment(*token));
                                self.test_cfg |= !node.has_error()
                                    && tokens.next().is_some_and(|token| token.kind() == "(")
                                    && tokens.next().is_some_and(|token| &source[token.byte_range()] == "test")
                                    && tokens.next().is_some_and(|token| token.kind() == ")")
                                    && tokens.next().is_none();
                            }
                        }
                        "cfg_attr" if !self.conditional_path => {
                            self.conditional_path = if let Some(arguments) = attribute.child_by_field_name("arguments") {
                                cfg_attr_can_set_path(arguments, source, deadline)?
                            } else {
                                true
                            };
                        }
                        "path" if self.path.is_none() => {
                            self.path = Some(
                                attribute.child_by_field_name("value")
                                    .and_then(|value| rust_string_value(value, source, deadline))
                                    .map_or(ModulePath::Unknown, ModulePath::Explicit),
                            );
                        }
                        _ => {}
                    }
                }
            }
            "line_comment" | "block_comment" => {
                let comment = &source[node.byte_range()];
                if (comment.starts_with("///") && !comment.starts_with("////"))
                    || (comment.starts_with("/**") && !comment.starts_with("/***"))
                {
                    self.start.get_or_insert_with(|| (node.start_byte(), node.start_position().row + 1));
                }
            }
            _ => return Some(false),
        }
        Some(true)
    }
}

fn is_rust_comment(node: tree_sitter::Node<'_>) -> bool {
    matches!(node.kind(), "line_comment" | "block_comment")
}

/// Whether this cfg_attr could set a built-in path. Its grammar uses token
/// trees, so commas inside the predicate, strings or nested metadata do not
/// split this list. Only descend into the arguments of another cfg_attr.
fn cfg_attr_can_set_path(
    arguments: tree_sitter::Node<'_>,
    source: &str,
    deadline: Instant,
) -> Option<bool> {
    let mut pending = vec![arguments];
    while let Some(arguments) = pending.pop() {
        if arguments.has_error() {
            return Some(true);
        }
        let mut cursor = arguments.walk();
        let mut tokens = arguments.children(&mut cursor)
            .skip(1).filter(|token| !is_rust_comment(*token)).peekable();
        let mut at_entry_start = false; // Skip the first entry (the predicate).
        while let Some(token) = tokens.next() {
            if Instant::now() >= deadline {
                return None;
            }
            if token.kind() == "," {
                at_entry_start = true;
                continue;
            }
            if !std::mem::take(&mut at_entry_start) {
                continue;
            }
            let name = source[token.byte_range()].trim_start_matches("r#");
            if !matches!(name, "path" | "cfg_attr")
                || tokens.peek().is_some_and(|next| source[next.byte_range()].starts_with(':'))
            {
                continue;
            }
            if name == "path" {
                return Some(true);
            }
            match tokens.next() {
                Some(nested) if nested.kind() == "token_tree" => pending.push(nested),
                _ => return Some(true), // Malformed nested cfg_attr is not evidence of a known path.
            }
        }
    }
    Some(false)
}

// A standalone file does not establish its crate-root or parent #[path] context.
// Keep both directory possibilities for non-mod.rs files, including lib/main.rs.
// An inline path replaces the pending stem; ordinary inline modules consume it.
// Explicit leaf paths at file scope use the parent in either context.
pub(super) fn module_directories(
    path: &str,
    node: tree_sitter::Node<'_>,
    source: &str,
    conventional: bool,
    inline_paths: &HashMap<usize, ModulePath>,
    deadline: Instant,
) -> Option<Option<Vec<PathBuf>>> {
    let path = Path::new(path);
    let base = path.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else { return Some(None) };
    let mut bases = vec![(base.clone(), None)];
    if stem != "mod" {
        bases.push((base, Some(stem)));
    }
    let mut modules = Vec::new();
    let mut ancestor = node.parent();
    while let Some(parent) = ancestor {
        if Instant::now() >= deadline {
            return None;
        }
        if parent.kind() == "mod_item" {
            modules.push(parent);
        }
        ancestor = parent.parent();
    }
    for module in modules.into_iter().rev() {
        if Instant::now() >= deadline {
            return None;
        }
        match inline_paths.get(&module.id()) {
            Some(ModulePath::Explicit(value)) => {
                for (base, pending_stem) in &mut bases {
                    *pending_stem = None;
                    base.push(value);
                }
            }
            Some(ModulePath::Conventional) => {
                let Some(name) = module.child_by_field_name("name") else { return Some(None) };
                for (base, pending_stem) in &mut bases {
                    if let Some(stem) = pending_stem.take() {
                        base.push(stem);
                    }
                    base.push(source[name.byte_range()].trim_start_matches("r#"));
                }
            }
            Some(ModulePath::Unknown) | None => return Some(None),
        }
    }
    let mut directories = Vec::new();
    for (mut base, pending_stem) in bases {
        if conventional && let Some(stem) = pending_stem {
            base.push(stem);
        }
        if !directories.contains(&base) {
            directories.push(base);
        }
    }
    Some(Some(directories))
}

// Decode only the string node selected by the grammar, never parse an attribute
// a second time. Unsupported or malformed literals do not advertise a path.
pub(super) fn rust_string_value(node: tree_sitter::Node<'_>, source: &str, deadline: Instant) -> Option<String> {
    if node.has_error() {
        return None;
    }
    if node.kind() == "raw_string_literal" {
        return Some(source[node.named_child(0)?.byte_range()].to_owned());
    }
    if node.kind() != "string_literal" {
        return None;
    }
    let text = source[node.byte_range()]
        .strip_prefix('"')?
        .strip_suffix('"')?;
    let mut chars = text.chars().peekable();
    let mut value = String::new();
    while let Some(ch) = chars.next() {
        if Instant::now() >= deadline {
            return None;
        }
        if ch != '\\' {
            value.push(ch);
            continue;
        }
        value.push(match chars.next()? {
            '\\' => '\\',
            '"' => '"',
            '\'' => '\'',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            '0' => '\0',
            'x' => {
                let a = chars.next()?.to_digit(16)?;
                let b = chars.next()?.to_digit(16)?;
                let byte = a * 16 + b;
                if byte > 127 {
                    return None;
                }
                char::from_u32(byte)?
            }
            'u' => {
                if chars.next()? != '{' {
                    return None;
                }
                let mut digits = String::new();
                loop {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    match chars.next()? {
                        '}' => break,
                        '_' => {}
                        ch if ch.is_ascii_hexdigit() => digits.push(ch),
                        _ => return None,
                    }
                }
                char::from_u32(u32::from_str_radix(&digits, 16).ok()?)?
            }
            '\n' | '\r' => {
                while chars.peek().is_some_and(char::is_ascii_whitespace) {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    chars.next();
                }
                continue;
            }
            _ => return None,
        });
    }
    Some(value)
}
