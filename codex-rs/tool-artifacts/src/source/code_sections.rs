//! On-demand source parsing shared by structure selectors and patch advisories.
//! No cache, filesystem traversal, or macro expansion belongs in the parser.
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use codex_tools::CanonicalByteRange;
use codex_tools::ToolProjectionInclusion;
use codex_tools::ToolProjectionSection;
use serde::Serialize;
use serde_json::json;

#[derive(Clone, Debug, Serialize)]
pub(crate) struct CodeItem {
    pub id: String,
    pub kind: &'static str,
    pub name: String,
    pub qualified_name: String,
    pub signature: String,
    pub signature_truncated: bool,
    pub start_line: usize,
    pub end_line: usize,
    pub definition_line: usize,
    pub is_test: bool,
    pub in_test_context: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linked_path: Option<String>,
    /// Possible locations when file context is unknown; existence is not checked.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub linked_path_candidates: Vec<String>,
    #[serde(skip)]
    module_candidate_group_size: usize,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    module_discovery_incomplete: bool,
    #[serde(skip)]
    in_test_cfg: bool,
    /// The item or a Rust owner header used for its qualified identity has errors.
    pub syntax_error: bool,
    /// Diagnostic-only spelling for trait methods; never an executable alias.
    #[serde(skip)]
    pub trait_method_alias: Option<String>,
    #[serde(skip)]
    pub start: usize,
    #[serde(skip)]
    pub header_end: usize,
    #[serde(skip)]
    pub end: usize,
}


const JAVASCRIPT: &str = "JavaScript";

fn has_extension(path: &str, extension: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, suffix)| suffix.eq_ignore_ascii_case(extension))
}

fn is_javascript(path: &str) -> bool {
    // Keep search_files' enclosing admission in search_hydration.js in sync.
    ["js", "mjs", "cjs", "jsx"].iter().any(|extension| has_extension(path, extension))
}

fn source_language(path: &str) -> Option<(&'static str, tree_sitter::Language)> {
    if has_extension(path, "rs") {
        Some(("Rust", tree_sitter_rust::LANGUAGE.into()))
    } else if has_extension(path, "py") {
        Some(("Python", tree_sitter_python::LANGUAGE.into()))
    } else if is_javascript(path) {
        Some((JAVASCRIPT, tree_sitter_javascript::LANGUAGE.into()))
    } else {
        None
    }
}

/// A JavaScript binding is an item only when an identifier names a function
/// or class value; destructuring patterns and other values are not indexed.
fn javascript_binding_kind(node: tree_sitter::Node<'_>) -> Option<&'static str> {
    if node.child_by_field_name("name")?.kind() != "identifier" {
        return None;
    }
    match node.child_by_field_name("value")?.kind() {
        "arrow_function" | "function_expression" | "generator_function" => Some("function"),
        "class" => Some("class"),
        _ => None,
    }
}

/// The exact JavaScript statement owning an item: the declaration of its only
/// binding (keyword and terminator included), then a wrapping export.
/// Decorators already belong to the class, method or export node.
fn javascript_statement(node: tree_sitter::Node<'_>) -> tree_sitter::Node<'_> {
    let mut statement = node;
    if node.kind() == "variable_declarator"
        && let Some(declaration) = node.parent().filter(|parent| {
            matches!(parent.kind(), "lexical_declaration" | "variable_declaration")
                && parent.named_child_count() == 1
        })
    {
        statement = declaration;
    }
    if let Some(export) = statement
        .parent()
        .filter(|parent| parent.kind() == "export_statement")
    {
        statement = export;
    }
    statement
}

fn parse_source(path: &str, source: &str, deadline: Instant) -> Option<tree_sitter::Tree> {
    if Instant::now() >= deadline {
        return None;
    }
    let (_, language) = source_language(path)?;
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&language).ok()?;
    let mut cancelled = |_: &tree_sitter::ParseState| {
        if Instant::now() >= deadline {
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    };
    parser.parse_with_options(
        &mut |offset, _| &source.as_bytes()[offset..],
        None,
        Some(tree_sitter::ParseOptions::new().progress_callback(&mut cancelled)),
    )
}

/// Rows end at `\n` only and columns count bytes, as in the parser's lexer.
fn advance_point(mut point: tree_sitter::Point, bytes: &[u8]) -> tree_sitter::Point {
    match memchr::memrchr(b'\n', bytes) {
        Some(last) => {
            point.row += memchr::memchr_iter(b'\n', bytes).count();
            point.column = bytes.len() - last - 1;
        }
        None => point.column += bytes.len(),
    }
    point
}

/// The one edit that turns `old` into `new`: everything between their common
/// byte prefix and suffix. Both ends sit on character boundaries, as an
/// editor's edits do. The lexer records one byte of lookahead past a token, so
/// an edit starting deeper inside the next character would escape that token.
fn spanning_edit(old: &str, new: &str) -> tree_sitter::InputEdit {
    let (old_bytes, new_bytes) = (old.as_bytes(), new.as_bytes());
    let shared = old_bytes.iter().zip(new_bytes).take_while(|(a, b)| a == b).count();
    // The shared bytes are the same text, so one boundary serves both sides.
    let start = old.floor_char_boundary(shared);
    let suffix = old_bytes[start..].iter().rev().zip(new_bytes[start..].iter().rev())
        .take_while(|(a, b)| a == b).count();
    let old_end = old.ceil_char_boundary(old.len() - suffix);
    let new_end = new.len() - (old.len() - old_end);
    let start_position = advance_point(tree_sitter::Point::default(), &old_bytes[..start]);
    tree_sitter::InputEdit {
        start_byte: start,
        old_end_byte: old_end,
        new_end_byte: new_end,
        start_position,
        old_end_position: advance_point(start_position, &old_bytes[start..old_end]),
        new_end_position: advance_point(start_position, &new_bytes[start..new_end]),
    }
}

/// Parse `source` reusing the unchanged subtrees of `old_tree`, an earlier
/// parse of `old_source` in this path's language. None means the caller parses
/// from nothing. Only an error-free tree built from an error-free tree is
/// returned. The parser never reuses an ERROR or MISSING node itself, but it
/// does reuse an unchanged ancestor that holds one, and recovery weighs its
/// alternatives against the whole parse stack, so a tree with recovery in it
/// is not known to equal a parse from nothing.
fn reparse_source(
    path: &str,
    old_source: &str,
    old_tree: &tree_sitter::Tree,
    source: &str,
    deadline: Instant,
) -> Option<tree_sitter::Tree> {
    if old_tree.root_node().has_error() || Instant::now() >= deadline {
        return None;
    }
    // Tree coordinates are 32-bit.
    if u32::try_from(old_source.len().max(source.len())).is_err() {
        return None;
    }
    let edit = spanning_edit(old_source, source);
    // An edit across most of the file leaves little to reuse, and marking it
    // copies every old node it touches.
    let replaced = edit.old_end_byte - edit.start_byte;
    let inserted = edit.new_end_byte - edit.start_byte;
    if replaced.max(inserted) > source.len() / 2 {
        return None;
    }
    let (_, language) = source_language(path)?;
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&language).ok()?;
    // The copy shares nodes with the caller's tree; the edit rewrites only its
    // own copies of the nodes it touches.
    let mut edited = old_tree.clone();
    edited.edit(&edit);
    let mut cancelled = |state: &tree_sitter::ParseState| {
        // Once every candidate parse is recovering, the result holds an error
        // and would be discarded below.
        if state.has_error() || Instant::now() >= deadline {
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    };
    let tree = parser.parse_with_options(
        &mut |offset, _| source.as_bytes().get(offset..).unwrap_or_default(),
        Some(&edited),
        Some(tree_sitter::ParseOptions::new().progress_callback(&mut cancelled)),
    )?;
    (!tree.root_node().has_error()).then_some(tree)
}

/// Count recovery nodes, not compiler diagnostics. Do not count nested ERROR
/// nodes again: parser recovery can otherwise multiply one broken construct.
fn recovery_errors(tree: &tree_sitter::Tree, deadline: Instant) -> Option<(usize, Option<usize>)> {
    let mut count = 0;
    let mut first_line = None;
    let mut cursor = tree.walk();
    loop {
        if Instant::now() >= deadline {
            return None;
        }
        let node = cursor.node();
        if node.is_error() || node.is_missing() {
            count += 1;
            first_line.get_or_insert_with(|| node.start_position().row + 1);
        } else if node.has_error() && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Some((count, first_line));
            }
        }
    }
}

/// Compare *isolated* JavaScript expressions in a counted replacement. The
/// surrounding file can be a dialect, a template or a minified bundle. Never
/// infer a whole-file syntax verdict from a fragment's recovery count.
pub fn javascript_extra_closer(before: &str, after: &str, deadline: Instant) -> Option<usize> {
    fn expression(tree: &tree_sitter::Tree) -> bool {
        let root = tree.root_node();
        !root.has_error()
            && root.named_child_count() == 1
            && root
                .named_child(0)
                .is_some_and(|n| n.kind() == "expression_statement")
    }

    if before.is_empty()
        || after.is_empty()
        || before == after
        || before.len().max(after.len()) > 8192
        || !after.contains([')', ']', '}'])
    {
        return None;
    }
    let new = parse_source("fragment.js", after, deadline)?;
    let mut node = new.root_node();
    if !node.has_error() {
        return None;
    }
    // Follow the first error branch only. A recovery spanning several
    // tokens, a missing token or a fragment boundary is not precise enough.
    while !node.is_error() {
        let mut cursor = node.walk();
        node = node.children(&mut cursor).find(tree_sitter::Node::has_error)?;
        if Instant::now() >= deadline {
            return None;
        }
    }
    let span = node.byte_range();
    if !matches!(after.get(span.clone())?, ")" | "]" | "}")
        || after[..span.start].trim().is_empty()
        || after[span.end..].trim().is_empty()
        || !expression(&parse_source("fragment.js", before, deadline)?)
    {
        return None;
    }
    // Localize the evidence: the one token must explain all recovery.
    // This is a parser probe only, never a suggested or automatic write.
    let mut without = after.to_owned();
    without.replace_range(span.clone(), "");
    expression(&parse_source("fragment.js", &without, deadline)?).then_some(span.start)
}

/// Deliberately conservative: only an increased recovery count is advisory
/// evidence of a possible regression. Equal/decreased counts may hide new errors,
/// but must not blame moved or differently recovered pre-existing errors.
///
/// The caller compares one receipt's files against one shared deadline and
/// owns `budget_reported`: exhaustion is reported once, on the first file it
/// stops; later files under that expired deadline return None.
pub fn syntax_regression(
    before_path: &str,
    path: &str,
    before: &str,
    after: &str,
    deadline: Instant,
    budget_reported: &mut bool,
) -> Option<serde_json::Value> {
    if before == after {
        return None;
    }
    let (language, _) = source_language(path)?;
    // No whole-file JavaScript syntax verdict. Files named .js
    // routinely carry dialect syntax this grammar recovers from, so a larger
    // recovery count there is not evidence that the edit broke anything.
    if language == JAVASCRIPT {
        return None;
    }
    let skipped = |reason| json!({
        "kind": "syntax_check_skipped", "path": path, "language": language,
        "advisory": true, "reason": reason,
        "message": "Syntax comparison unavailable; no compilation or correctness evidence.",
    });
    if source_language(before_path).map(|(name, _)| name) != Some(language) {
        return Some(skipped("language_changed"));
    }
    // Bound synchronous advisory work across the entire receipt, using the
    // caller's shared deadline. Never make patch success depend on parsing.
    if before.len().max(after.len()) > 1024 * 1024 {
        return Some(skipped("source_size_limit"));
    }
    let compare = || {
        let old = parse_source(path, before, deadline)?;
        let (old_count, _) = recovery_errors(&old, deadline)?;
        // An error-free before tree seeds the after parse. A reparse that
        // meets recovery is discarded, so a nonzero count always comes from
        // a parse from nothing.
        let new = reparse_source(path, before, &old, after, deadline)
            .or_else(|| parse_source(path, after, deadline))?;
        let (new_count, first_line) = recovery_errors(&new, deadline)?;
        Some((old_count, new_count, first_line))
    };
    let Some((before_errors, after_errors, first_line)) = compare() else {
        let mut skip = skipped("parser_unavailable_or_budget_exhausted");
        if Instant::now() >= deadline {
            if std::mem::replace(budget_reported, true) {
                return None;
            }
            skip["message"] = json!("Shared syntax-check time budget exhausted; this and later Rust/Python files in this patch were not compared. No compilation or correctness evidence.");
        }
        return Some(skip);
    };
    (after_errors > before_errors).then(|| json!({
        "kind": "syntax_regression", "path": path, "language": language,
        "parser": "tree-sitter", "advisory": true,
        "before_errors": before_errors, "after_errors": after_errors,
        // Recovery can be downstream of the actual mistake, or pre-existing.
        "first_recovery_line": first_line,
        "message": format!("Possible {language} syntax regression: parser recovery errors increased from {before_errors} to {after_errors}. Parsing is not compilation or correctness evidence."),
    }))
}

/// Qualified function bodies for bounded, evidence-scoped change assessment.
/// Reuses selector parsing; ambiguity/recovery is not a preservation verdict.
pub fn function_bodies<'a>(
    path: &str, source: &'a str, deadline: Instant,
) -> Option<Vec<(String, &'a str)>> {
    if source.len() > 256 * 1024 { return None; }
    // JavaScript functions assigned to properties or passed as arguments are
    // not indexed, so its items cannot stand for every function body.
    if is_javascript(path) { return None; }
    let (items, complete) = parse_with_completeness(path, source, "", deadline)?;
    if !complete || items.len() > 2048 { return None; }
    Some(items.into_iter().filter(|item| matches!(item.kind, "fn" | "def"))
        .map(|item| (item.qualified_name, &source[item.start..item.end])).collect())
}

pub(super) fn parse_with_completeness(
    path: &str,
    source: &str,
    sha256: &str,
    deadline: Instant,
) -> Option<(Vec<CodeItem>, bool)> {
    let tree = parse_source(path, source, deadline)?;
    let mut items = Vec::new();
    let complete = index_tree(path, source, sha256, deadline, &tree, |item, _, _| {
        items.push(item);
    })?;
    Some((items, complete))
}

/// `parse_with_completeness` for a caller that keeps trees between versions of
/// one file. `basis` is an earlier tree with the exact text it was parsed
/// from; the parse starts from it when that is sound. The new tree is returned
/// for the next version to start from. The items are indexed from the whole
/// tree either way.
pub(super) fn parse_with_basis(
    path: &str,
    source: &str,
    sha256: &str,
    deadline: Instant,
    basis: Option<(&str, &tree_sitter::Tree)>,
) -> Option<(Vec<CodeItem>, bool, tree_sitter::Tree)> {
    let tree = basis
        .and_then(|(old_source, old_tree)| {
            reparse_source(path, old_source, old_tree, source, deadline)
        })
        .or_else(|| parse_source(path, source, deadline))?;
    let mut items = Vec::new();
    let complete = index_tree(path, source, sha256, deadline, &tree, |item, _, _| {
        items.push(item);
    })?;
    Some((items, complete, tree))
}

// An expression already represented by its named binding must not compete
// with that same binding for enclosing lookups.
fn is_unindexed_javascript_function(node: tree_sitter::Node<'_>) -> bool {
    !node.parent().is_some_and(|parent| {
        parent.kind() == "variable_declarator"
            && parent.child_by_field_name("value") == Some(node)
            && javascript_binding_kind(parent) == Some("function")
    })
}

fn index_tree<'tree>(
    path: &str,
    source: &str,
    sha256: &str,
    deadline: Instant,
    tree: &'tree tree_sitter::Tree,
    mut emit_item: impl FnMut(CodeItem, tree_sitter::Node<'tree>, Option<tree_sitter::Node<'tree>>),
) -> Option<bool> {
    let rust = has_extension(path, "rs");
    let javascript = is_javascript(path);
    let complete = !tree.root_node().has_error();
    // Charge owned identities before materialization, including repeated
    // ancestor prefixes. Cache admission happens later and cannot bound this.
    let mut remaining_outline_bytes = 8 * 1024 * 1024_usize;
    let mut charge = |bytes| {
        remaining_outline_bytes = remaining_outline_bytes.checked_sub(bytes)?;
        Some(())
    };
    let mut test_contexts = HashMap::new();
    let mut inline_module_paths = HashMap::new();
    // Tree-sitter previous siblings are found by rescanning from their parent.
    // Consume the preceding attribute/comment run once, during the forward walk.
    let mut prefixes = vec![RustPrefix::default()];
    let mut cursor = tree.walk();
    loop {
        if Instant::now() >= deadline {
            return None;
        }
        let node = cursor.node();
        let prefix = if rust && node.is_named() {
            let pending = prefixes.last_mut()?;
            if pending.observe(node, source, deadline)? {
                RustPrefix::default()
            } else {
                std::mem::take(pending)
            }
        } else {
            RustPrefix::default()
        };
        let kind = match node.kind() {
            "function_item" | "function_signature_item" => Some("fn"),
            "struct_item" => Some("struct"),
            "enum_item" => Some("enum"),
            "trait_item" => Some("trait"),
            "impl_item" => Some("impl"),
            "mod_item" => Some("mod"),
            "const_item" => Some("const"),
            "static_item" => Some("static"),
            "type_item" | "associated_type" => Some("type"),
            "union_item" => Some("union"),
            "macro_definition" => Some("macro"),
            "foreign_mod_item" => Some("extern"),
            "extern_crate_declaration" => Some("extern_crate"),
            "use_declaration" => Some("use"),
            "function_definition" => Some("def"),
            "class_definition" => Some("class"),
            "function_declaration" | "generator_function_declaration" if javascript => Some("function"),
            "class_declaration" if javascript => Some("class"),
            "method_definition" if javascript => Some("method"),
            "variable_declarator" if javascript => javascript_binding_kind(node),
            "arrow_function" | "function_expression" | "generator_function"
                if javascript && is_unindexed_javascript_function(node) => Some("function_expression"),
            _ => None,
        };
        if let Some(kind) = kind {
            // A JavaScript binding's body belongs to its function or class value.
            let body = if javascript && node.kind() == "variable_declarator" {
                node.child_by_field_name("value")
                    .and_then(|value| value.child_by_field_name("body"))
            } else {
                node.child_by_field_name("body")
            };
            // The node itself, except for JavaScript's owning statement.
            let enclosure_only = kind == "function_expression";
            let extent = if javascript && !enclosure_only {
                javascript_statement(node)
            } else {
                node
            };
            let signature_end = body.map_or(node.end_byte(), |body| body.start_byte());
            let signature = source[extent.start_byte()..signature_end].trim();
            let name = node
                .child_by_field_name("name")
                .or_else(|| node.child_by_field_name("type"))
                .map_or(kind, |name| &source[name.byte_range()]);
            charge(512 + name.len().saturating_mul(2))?;
            let name = name.to_owned();
            let mut start = extent.start_byte();
            let mut qualifiers = Vec::new();
            let mut trait_alias = None;
            let mut in_test_context = prefix.test_cfg;
            let mut in_test_cfg = prefix.test_cfg;
            let mut syntax_error = extent.has_error();
            let mut ancestor = node.parent();
            while let Some(parent) = ancestor {
                if Instant::now() >= deadline {
                    return None;
                }
                if let Some(&(parent_test_context, parent_test_cfg)) = test_contexts.get(&parent.id()) {
                    in_test_context |= parent_test_context;
                    in_test_cfg |= parent_test_cfg;
                }
                if matches!(
                    parent.kind(),
                    "impl_item"
                        | "trait_item"
                        | "mod_item"
                        | "function_item"
                        | "class_definition"
                        | "function_definition"
                ) || javascript
                    && matches!(
                        parent.kind(),
                        "class_declaration"
                            | "function_declaration"
                            | "generator_function_declaration"
                            | "method_definition"
                            | "variable_declarator"
                    )
                {
                    if rust && parent.has_error() {
                        // Qualifiers also depend on recovered owner syntax. Inspect
                        // only the header: another method's broken body must not
                        // taint this item's otherwise sound identity.
                        let header_end = parent
                            .child_by_field_name("body")
                            .map_or(parent.end_byte(), |body| body.start_byte());
                        let mut header_cursor = parent.walk();
                        syntax_error |= parent
                            .children(&mut header_cursor)
                            .filter(|child| child.end_byte() <= header_end)
                            .any(|child| child.has_error() || child.is_missing());
                    }
                    let owner = if parent.kind() == "impl_item" {
                        parent.child_by_field_name("type")
                    } else {
                        parent.child_by_field_name("name")
                    };
                    // A JavaScript destructuring pattern names no single owner.
                    let owner = owner.filter(|owner| {
                        parent.kind() != "variable_declarator" || owner.kind() == "identifier"
                    });
                    if let Some(mut owner) = owner {
                        if parent.kind() == "impl_item"
                            && let Some(trait_name) = parent.child_by_field_name("trait")
                        {
                            charge(owner.byte_range().len()
                                .saturating_add(trait_name.byte_range().len())
                                .saturating_add(8))?;
                            qualifiers.push(format!(
                                "<{} as {}>",
                                &source[owner.byte_range()],
                                &source[trait_name.byte_range()]
                            ));
                            if kind == "fn" && trait_alias.is_none() {
                                // Both the type and trait can contain generics;
                                // recover the type from grammar nodes, not text.
                                while owner.kind() == "generic_type" {
                                    let Some(base) = owner.child_by_field_name("type") else {
                                        break;
                                    };
                                    owner = base;
                                }
                                charge(owner.byte_range().len())?;
                                trait_alias = Some((
                                    qualifiers.len() - 1,
                                    source[owner.byte_range()].to_owned(),
                                ));
                            }
                            ancestor = parent.parent();
                            continue;
                        }
                        // `impl<T> Type<T>` is addressed as Type::method.
                        while owner.kind() == "generic_type" {
                            let Some(base) = owner.child_by_field_name("type") else {
                                break;
                            };
                            owner = base;
                        }
                        charge(owner.byte_range().len().saturating_add(2))?;
                        qualifiers.push(source[owner.byte_range()].to_owned());
                    }
                }
                ancestor = parent.parent();
            }
            qualifiers.reverse();
            let qualifier_bytes = qualifiers.iter()
                .map(|part| part.len().saturating_add(2)).sum::<usize>();
            charge(qualifier_bytes.saturating_mul(if trait_alias.is_some() { 3 } else { 1 }))?;
            let trait_method_alias = trait_alias.map(|(index, owner)| {
                let mut alias = qualifiers.clone();
                let index = alias.len() - index - 1;
                alias[index] = owner;
                alias.push(name.clone());
                alias.join("::")
            });
            // Keep outline names compatible while giving impl blocks a
            // selectable identity distinct from the type definition.
            qualifiers.push(if kind == "impl" {
                match node.child_by_field_name("trait") {
                    Some(trait_name) => {
                        charge(trait_name.byte_range().len().saturating_mul(2))?;
                        format!("impl {} for {name}", &source[trait_name.byte_range()])
                    }
                    None => format!("impl {name}"),
                }
            } else {
                name.clone()
            });
            let qualified_name = if enclosure_only {
                String::new()
            } else {
                qualifiers.join(if rust { "::" } else { "." })
            };
            let mut start_line = extent.start_position().row + 1;
            let is_test = if rust {
                kind == "mod" && name == "tests"
                    || prefix.test_attribute
                    || kind == "fn" && prefix.parameterized_test
            } else if javascript {
                // JavaScript tests are calls, not declarations named by convention.
                false
            } else {
                kind == "def" && name.starts_with("test_")
                    || kind == "class" && name.starts_with("Test")
            };
            if rust {
                if let Some((byte, line)) = prefix.start {
                    start = byte;
                    start_line = line;
                }
            } else if let Some(parent) = node
                .parent()
                .filter(|parent| parent.kind() == "decorated_definition")
            {
                start = parent.start_byte();
                start_line = parent.start_position().row + 1;
            }
            let module_path = if prefix.conditional_path {
                ModulePath::Unknown
            } else {
                prefix.path.unwrap_or(ModulePath::Conventional)
            };
            // Bound outline metadata; the complete signature remains in the exact section.
            let mut linked_path_candidates = Vec::new();
            let mut linked_path = None;
            let mut module_candidate_group_size = 0;
            let mut module_discovery_incomplete = false;
            if rust && kind == "mod" {
                if body.is_some() {
                    inline_module_paths.insert(node.id(), module_path);
                } else {
                    let explicit = match &module_path {
                        ModulePath::Conventional => Some(None),
                        ModulePath::Explicit(value) => Some(Some(value)),
                        ModulePath::Unknown => None,
                    };
                    let bases = if let Some(explicit) = explicit {
                        module_directories(path, node, source, explicit.is_none(), &inline_module_paths, deadline)?
                    } else {
                        None
                    };
                    if let Some((bases, explicit)) = bases.zip(explicit) {
                        if let Some(value) = explicit {
                            module_candidate_group_size = 1;
                            for base in bases {
                                let candidate = base.join(value).to_string_lossy().into_owned();
                                if !linked_path_candidates.contains(&candidate) {
                                    linked_path_candidates.push(candidate);
                                }
                            }
                            if linked_path_candidates.len() == 1 {
                                linked_path = linked_path_candidates.pop();
                            }
                        } else {
                            module_candidate_group_size = 2;
                            let name = name.trim_start_matches("r#");
                            for base in bases {
                                linked_path_candidates.push(
                                    base.join(format!("{name}.rs"))
                                        .to_string_lossy()
                                        .into_owned(),
                                );
                                linked_path_candidates.push(
                                    base.join(name)
                                        .join("mod.rs")
                                        .to_string_lossy()
                                        .into_owned(),
                                );
                            }
                        }
                    } else {
                        module_discovery_incomplete = true;
                    }
                }
            }
            let signature_limit = signature.floor_char_boundary(512);
            in_test_context |= is_test;
            test_contexts.insert(node.id(), (in_test_context, in_test_cfg));
            emit_item(CodeItem {
                id: format!("code:{sha256}:{}", node.start_byte()),
                kind,
                name,
                qualified_name,
                signature: signature[..signature_limit].to_owned(),
                signature_truncated: signature_limit < signature.len(),
                start_line,
                end_line: extent.end_position().row + 1,
                definition_line: node
                    .child_by_field_name("name")
                    .map_or(node.start_position().row + 1, |name| {
                        name.start_position().row + 1
                    }),
                is_test,
                in_test_context,
                linked_path,
                linked_path_candidates,
                module_candidate_group_size,
                module_discovery_incomplete,
                in_test_cfg,
                syntax_error,
                trait_method_alias,
                start,
                header_end: signature_end,
                end: extent.end_byte(),
            }, node, body);
        }
        if cursor.goto_first_child() {
            prefixes.push(RustPrefix::default());
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return Some(complete);
            }
            prefixes.pop();
        }
    }
}

/// Module links derived without evaluating cfg or expanding macros. Syntax
/// recovery and unresolved path attributes are separate knowledge gaps.
pub struct CompilationModulePaths {
    pub paths: Vec<PathBuf>,
    pub syntax_complete: bool,
    pub discovery_complete: bool,
}

/// Resolve the parser's context-dependent module candidates when a compilation
/// owner supplies crate-root context and a shared deadline. No directory
/// enumeration is performed; missing declared modules remain named inputs.
pub fn compilation_module_paths(
    path: &Path,
    source: &str,
    crate_root: bool,
    deadline: Instant,
) -> Option<CompilationModulePaths> {
    let (items, syntax_complete) =
        parse_with_completeness(&path.to_string_lossy(), source, "compilation-input", deadline)?;
    let use_first = crate_root || path.file_stem().is_some_and(|stem| stem == "mod");
    let mut paths = Vec::new();
    let mut discovery_complete = true;
    for item in items {
        if Instant::now() >= deadline {
            return None;
        }
        if item.kind != "mod" || item.in_test_cfg {
            continue;
        }
        discovery_complete &= !item.module_discovery_incomplete;
        if let Some(path) = item.linked_path {
            paths.push(PathBuf::from(path));
            continue;
        }
        let count = item.module_candidate_group_size.min(item.linked_path_candidates.len());
        let start = if use_first { 0 } else { item.linked_path_candidates.len() - count };
        paths.extend(
            item.linked_path_candidates.into_iter().skip(start).take(count).map(PathBuf::from),
        );
    }
    (Instant::now() < deadline).then_some(CompilationModulePaths {
        paths,
        syntax_complete,
        discovery_complete,
    })
}

/// Why a completion-time outline could not establish existing-test changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExistingTestAnalysisGap {
    SharedBudgetExhausted,
    SyntaxRecovery,
    UnsupportedOutline,
    OutlineUnavailable,
    AmbiguousPythonDefinitions,
}

impl ExistingTestAnalysisGap {
    pub fn label(self) -> &'static str {
        match self {
            Self::SharedBudgetExhausted => "shared_analysis_budget_exhausted",
            Self::SyntaxRecovery => "parser_recovery",
            Self::UnsupportedOutline => "unsupported_outline",
            Self::OutlineUnavailable => "outline_unavailable",
            Self::AmbiguousPythonDefinitions => "ambiguous_python_definitions",
        }
    }
}

/// Whether `after` removes or rewrites a test item of `before`: an item under
/// a test attribute or `#[cfg(test)]` (every item when `whole_file_is_test`),
/// compared by qualified name, occurrence count, exact text and enclosing
/// execution-policy headers. Non-declaration test-scope statements retain
/// fixtures/oracles without treating a new sibling test as an existing edit.
/// Duplicate Python bindings relevant to an existing test preclude an
/// unchanged result without resolving which definitions execute.
/// A gap is not evidence about whether a test was changed.
pub fn existing_tests_changed(
    path: &str,
    before: &str,
    after: Option<&str>,
    whole_file_is_test: bool,
    deadline: Instant,
) -> Result<bool, ExistingTestAnalysisGap> {
    use ExistingTestAnalysisGap::*;

    #[derive(Eq, Hash, PartialEq)]
    enum ExecutionHeader<'a> {
        Declaration(&'a str),
        Control {
            text: &'a str,
            preceding_clauses: Vec<&'a str>,
        },
    }

    // Test fingerprint (identity, text, enclosing headers) -> occurrence count.
    type TestOccurrences<'a> = HashMap<(String, Vec<&'a str>, Vec<ExecutionHeader<'a>>), usize>;

    #[derive(Default)]
    struct PythonDefinitions {
        count: usize,
        relevant_to_test: bool,
    }

    #[derive(Default)]
    struct TestEvidence<'a> {
        occurrences: TestOccurrences<'a>,
        python_definitions: HashMap<String, PythonDefinitions>,
    }

    fn tests<'a>(
        path: &str,
        source: &'a str,
        whole_file_is_test: bool,
        deadline: Instant,
    ) -> Result<TestEvidence<'a>, ExistingTestAnalysisGap> {
        struct Scope<'tree, 'source> {
            node: tree_sitter::Node<'tree>,
            end: usize,
            cursor: usize,
            name: String,
            header: &'source str,
            active: bool,
            statements: Vec<&'source str>,
            body: Option<tree_sitter::TreeCursor<'tree>>,
            brace_delimited: bool,
            python: bool,
        }
        impl<'tree, 'source> Scope<'tree, 'source> {
            fn set_body(&mut self, node: tree_sitter::Node<'tree>) {
                self.brace_delimited = node.kind() == "declaration_list";
                self.python = matches!(node.kind(), "module" | "block");
                let mut cursor = node.walk();
                self.body = (self.active && cursor.goto_first_child()).then_some(cursor);
            }

            fn collect(&mut self, source: &'source str, end: usize, deadline: Instant) -> Option<()> {
                let mut finished = false;
                if let Some(cursor) = &mut self.body {
                    loop {
                        if Instant::now() >= deadline {
                            return None;
                        }
                        let node = cursor.node();
                        if node.start_byte() >= end {
                            break;
                        }
                        if node.end_byte() > self.cursor {
                            let header_end = if self.python {
                                python_control_header_end(node, deadline).ok()?
                            } else {
                                None
                            };
                            if let Some(header_end) = header_end {
                                if node.start_byte() >= self.cursor && header_end <= end {
                                    self.statements.push(&source[node.start_byte()..header_end]);
                                }
                                if cursor.goto_first_child_for_byte(header_end.max(self.cursor)).is_some() {
                                    continue;
                                }
                            } else if self.python && node.kind() == "block" && cursor.goto_first_child() {
                                // A declaration insertion inside a suite must not
                                // change how its existing statements are grouped.
                                continue;
                            } else if node.start_byte() >= self.cursor && node.end_byte() <= end {
                                let scope_brace = self.brace_delimited && cursor.depth() == 1
                                    && matches!(node.kind(), "{" | "}");
                                if !scope_brace {
                                    self.statements.push(&source[node.byte_range()]);
                                }
                            } else if cursor.goto_first_child() {
                                // A non-declaration parent can straddle an indexed
                                // declaration. Keep its syntax outside that range only.
                                continue;
                            }
                        }
                        loop {
                            if cursor.goto_next_sibling() {
                                break;
                            }
                            cursor.goto_parent();
                            if cursor.depth() == 0 {
                                finished = true;
                                break;
                            }
                        }
                        if finished {
                            break;
                        }
                    }
                }
                if finished {
                    self.body = None;
                }
                self.cursor = end;
                Some(())
            }

            fn record(
                mut self,
                owners: &[Self],
                source: &'source str,
                deadline: Instant,
                tests: &mut TestOccurrences<'source>,
            ) -> Result<(), ExistingTestAnalysisGap> {
                self.collect(source, self.end, deadline).ok_or(SharedBudgetExhausted)?;
                if self.active && !self.statements.is_empty() {
                    let headers = if self.python {
                        python_execution_headers(Some(self.node), source, deadline)?
                    } else {
                        owners
                            .iter()
                            .chain(std::iter::once(&self))
                            .map(|owner| ExecutionHeader::Declaration(owner.header))
                            .collect()
                    };
                    *tests
                        .entry((format!("scope:{}", self.name), self.statements, headers))
                        .or_insert(0) += 1;
                }
                Ok(())
            }
        }
        // Control-flow statements with suites are structural ancestors, not
        // single fixture slices. Keep each header and its statement slices in
        // the same form even when a new declaration is inserted in a suite.
        fn python_control_header_end(
            node: tree_sitter::Node<'_>,
            deadline: Instant,
        ) -> Result<Option<usize>, ExistingTestAnalysisGap> {
            if !matches!(node.kind(),
                "if_statement" | "elif_clause" | "else_clause" | "for_statement" | "while_statement"
                    | "try_statement" | "except_clause" | "finally_clause" | "with_statement"
                    | "match_statement" | "case_clause"
            ) {
                return Ok(None);
            }
            let mut cursor = node.walk();
            let mut colon = None;
            for child in node.children(&mut cursor) {
                if Instant::now() >= deadline {
                    return Err(SharedBudgetExhausted);
                }
                if child.kind() == "block" {
                    return Ok(colon);
                }
                if child.kind() == ":" {
                    colon = Some(child.end_byte());
                }
            }
            Ok(None)
        }

        fn python_execution_headers<'source>(
            mut ancestor: Option<tree_sitter::Node<'_>>,
            source: &'source str,
            deadline: Instant,
        ) -> Result<Vec<ExecutionHeader<'source>>, ExistingTestAnalysisGap> {
            let control_text = |node: tree_sitter::Node<'_>| {
                let end = python_control_header_end(node, deadline)?.ok_or(OutlineUnavailable)?;
                source.get(node.start_byte()..end).ok_or(OutlineUnavailable)
            };
            let mut headers = Vec::new();
            while let Some(node) = ancestor {
                if Instant::now() >= deadline {
                    return Err(SharedBudgetExhausted);
                }
                ancestor = node.parent();
                match node.kind() {
                    "module" | "block" | "decorated_definition" => {}
                    "class_definition" | "function_definition" => {
                        let body = node.child_by_field_name("body").ok_or(OutlineUnavailable)?;
                        let start = ancestor
                            .filter(|parent| parent.kind() == "decorated_definition")
                            .map_or(node.start_byte(), |parent| parent.start_byte());
                        let text = source.get(start..body.start_byte()).ok_or(OutlineUnavailable)?;
                        headers.push(ExecutionHeader::Declaration(text));
                    }
                    kind => {
                        let text = control_text(node)?;
                        // An arm can also depend on earlier sibling clauses, but not
                        // on later independent additions. Walk forward: tree-sitter's
                        // previous-sibling lookup can rescan from the parent.
                        let mut preceding_clauses = Vec::new();
                        if let Some(parent) = ancestor {
                            let preceding_kind = match (kind, parent.kind()) {
                                ("elif_clause" | "else_clause", "if_statement") => Some("elif_clause"),
                                ("except_clause" | "else_clause" | "finally_clause", "try_statement") => {
                                    Some("except_clause")
                                }
                                ("case_clause", "block") => Some("case_clause"),
                                _ => None,
                            };
                            if let Some(preceding_kind) = preceding_kind {
                                let mut cursor = parent.walk();
                                let mut found = false;
                                for sibling in parent.named_children(&mut cursor) {
                                    if Instant::now() >= deadline {
                                        return Err(SharedBudgetExhausted);
                                    }
                                    if sibling == node {
                                        found = true;
                                        break;
                                    }
                                    if sibling.kind() == preceding_kind {
                                        preceding_clauses.push(control_text(sibling)?);
                                    }
                                }
                                if !found {
                                    return Err(OutlineUnavailable);
                                }
                            }
                        }
                        headers.push(ExecutionHeader::Control { text, preceding_clauses });
                    }
                }
            }
            headers.reverse();
            Ok(headers)
        }

        let python = has_extension(path, "py");
        if !has_extension(path, "rs") && !python {
            return Err(UnsupportedOutline);
        }
        let unavailable = || {
            if Instant::now() >= deadline {
                SharedBudgetExhausted
            } else {
                OutlineUnavailable
            }
        };
        let tree = parse_source(path, source, deadline).ok_or_else(unavailable)?;
        let mut items = Vec::new();
        let complete = index_tree(path, source, "", deadline, &tree, |item, node, body| {
            items.push((item, node, body));
        }).ok_or_else(unavailable)?;
        if !complete {
            return Err(SyntaxRecovery);
        }
        let mut evidence = TestEvidence::default();
        let mut root = Scope {
            node: tree.root_node(),
            end: source.len(),
            cursor: 0,
            name: String::new(),
            header: "",
            active: whole_file_is_test,
            statements: Vec::new(),
            body: None,
            brace_delimited: false,
            python: false,
        };
        root.set_body(tree.root_node());
        let mut owners = vec![root];
        for (item, node, body) in items {
            if Instant::now() >= deadline {
                return Err(SharedBudgetExhausted);
            }
            if item.syntax_error {
                return Err(SyntaxRecovery);
            }
            while owners.len() > 1 && owners.last().ok_or(OutlineUnavailable)?.end <= item.start {
                let owner = owners.pop().ok_or(OutlineUnavailable)?;
                owner.record(&owners, source, deadline, &mut evidence.occurrences)?;
            }
            let owner = owners.last_mut().ok_or(OutlineUnavailable)?;
            // A leaf is fingerprinted in full; do not separately traverse its
            // nested declarations or use their offsets as occurrence identity.
            if item.start < owner.cursor {
                continue;
            }
            owner.collect(source, item.start, deadline).ok_or(SharedBudgetExhausted)?;
            owner.cursor = item.end;
            let active = whole_file_is_test || item.in_test_context;
            if python {
                let definitions = evidence.python_definitions.entry(item.qualified_name.clone()).or_default();
                definitions.count += 1;
                if active {
                    definitions.relevant_to_test = true;
                    // Redefining a class also shadows its tests, even when the
                    // other class declaration defines no tests of its own.
                    for scope in owners.iter().skip(1) {
                        if Instant::now() >= deadline {
                            return Err(SharedBudgetExhausted);
                        }
                        evidence
                            .python_definitions
                            .get_mut(&scope.name)
                            .ok_or(OutlineUnavailable)?
                            .relevant_to_test = true;
                    }
                }
            }
            if let Some(body) = body
                && matches!(item.kind, "mod" | "impl" | "trait" | "class" | "extern")
            {
                let mut scope = Scope {
                    node,
                    end: item.end,
                    cursor: item.header_end,
                    name: item.qualified_name,
                    header: &source[item.start..item.header_end],
                    active,
                    statements: Vec::new(),
                    body: None,
                    brace_delimited: false,
                    python: false,
                };
                scope.set_body(body);
                owners.push(scope);
            } else if active {
                let headers = if python {
                    python_execution_headers(node.parent(), source, deadline)?
                } else {
                    owners.iter().map(|owner| ExecutionHeader::Declaration(owner.header)).collect()
                };
                *evidence
                    .occurrences
                    .entry((format!("item:{}", item.qualified_name), vec![&source[item.start..item.end]], headers))
                    .or_insert(0) += 1;
            }
        }
        while let Some(owner) = owners.pop() {
            owner.record(&owners, source, deadline, &mut evidence.occurrences)?;
        }
        Ok(evidence)
    }
    if after == Some(before) {
        return Ok(false);
    }
    let before = tests(path, before, whole_file_is_test, deadline)?;
    if before.occurrences.is_empty() {
        return Ok(false);
    }
    let after = match after {
        Some(after) => tests(path, after, whole_file_is_test, deadline)?,
        None => return Ok(true),
    };
    for (fingerprint, count) in &before.occurrences {
        if Instant::now() >= deadline {
            return Err(SharedBudgetExhausted);
        }
        if after.occurrences.get(fingerprint).copied().unwrap_or(0) < *count {
            return Ok(true);
        }
    }
    // Equal counts are not evidence of preservation when execution order
    // selects which same-name definition is visible. Names unrelated to
    // existing tests (including new independent tests) do not affect this.
    for (name, definitions) in &before.python_definitions {
        if Instant::now() >= deadline {
            return Err(SharedBudgetExhausted);
        }
        if definitions.relevant_to_test
            && (definitions.count > 1
                || after.python_definitions.get(name).is_some_and(|next| next.count > 1))
        {
            return Err(AmbiguousPythonDefinitions);
        }
    }
    Ok(false)
}

enum ModulePath {
    Conventional,
    Explicit(String),
    Unknown,
}

#[derive(Default)]
struct RustPrefix {
    start: Option<(usize, usize)>,
    test_attribute: bool,
    parameterized_test: bool,
    test_cfg: bool,
    path: Option<ModulePath>,
    conditional_path: bool,
}

impl RustPrefix {
    /// Returns true for named siblings that do not end the prefix run.
    fn observe(&mut self, node: tree_sitter::Node<'_>, source: &str, deadline: Instant) -> Option<bool> {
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
fn module_directories(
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
fn rust_string_value(node: tree_sitter::Node<'_>, source: &str, deadline: Instant) -> Option<String> {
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

pub(super) fn item_sections(
    items: &[CodeItem],
    parse_complete: bool,
    deadline: Instant,
) -> Option<Vec<ToolProjectionSection>> {
    let mut sections = Vec::with_capacity(items.len() + 1);
    for item in items {
        if Instant::now() >= deadline {
            return None;
        }
        let value = (item.kind != "use").then(|| {
            let mut identity = json!({
                "kind": item.kind,
                "start_line": item.start_line,
                "end_line": item.end_line,
            });
            if !item.qualified_name.is_empty() {
                identity["qualified_name"] = item.qualified_name.as_str().into();
            }
            if item.syntax_error {
                identity["syntax_error"] = true.into();
            }
            identity
        });
        sections.push(ToolProjectionSection {
            id: item.id.clone(),
            value: value.map(|identity| {
                let mut object = serde_json::Map::new();
                object.insert("_code_identity".into(), identity);
                serde_json::Value::Object(object)
            }),
            exact_bytes: (item.end - item.start) as u64,
            inclusion: ToolProjectionInclusion::Included,
            canonical_range: Some(CanonicalByteRange::new(item.start as u64, item.end as u64)),
            children: Vec::new(),
            recovery_chunk_bytes: None,
        });
    }
    sections.push(ToolProjectionSection {
        id: "_code_index".into(),
        value: Some(json!({"parse_complete": parse_complete})),
        exact_bytes: 0,
        inclusion: ToolProjectionInclusion::Directory,
        canonical_range: None,
        children: Vec::new(),
        recovery_chunk_bytes: None,
    });
    (Instant::now() < deadline).then_some(sections)
}

pub(super) fn code_outline_sections(
    items: &[CodeItem],
    deadline: Instant,
) -> Option<Vec<ToolProjectionSection>> {
    // Imports are not definitions: one row each used to fill the first pages
    // of a large file before any item. Their exact sections stay addressable;
    // the directory only summarizes where they are.
    const MAX_IMPORT_RANGES: usize = 16;
    let mut import_ranges = Vec::<(usize, usize, usize)>::new();
    let mut import_range_count = 0;
    let mut previous_was_import = false;
    let mut rows = Vec::new();
    for item in items {
        if Instant::now() >= deadline {
            return None;
        }
        if item.qualified_name.is_empty() {
            continue;
        }
        let import = item.kind == "use";
        if import {
            if !previous_was_import {
                import_range_count += 1;
                if import_range_count <= MAX_IMPORT_RANGES {
                    import_ranges.push((item.start_line, item.end_line, 1));
                }
            } else if import_range_count <= MAX_IMPORT_RANGES
                && let Some(run) = import_ranges.last_mut()
            {
                run.1 = item.end_line;
                run.2 += 1;
            }
        } else {
            rows.push(item);
        }
        previous_was_import = import;
    }
    let mut outline = outline_sections(rows.into_iter(), deadline)?;
    if let Some(value) = outline.first_mut().and_then(|section| section.value.as_mut())
        && !import_ranges.is_empty()
    {
        value["import_ranges"] = import_ranges.iter()
            .map(|(start_line, end_line, count)| json!({"start_line": start_line, "end_line": end_line, "count": count}))
            .collect();
        if import_range_count > MAX_IMPORT_RANGES {
            value["omitted_import_ranges"] = (import_range_count - MAX_IMPORT_RANGES).into();
        }
    }
    (Instant::now() < deadline).then_some(outline)
}

/// Shared bounded directory pages; exact source ranges remain with their owner.
pub(super) fn outline_sections<'a, T: Serialize + 'a>(
    items: impl ExactSizeIterator<Item = &'a T>,
    deadline: Instant,
) -> Option<Vec<ToolProjectionSection>> {
    outline_pages(items.len(), items.map(serde_json::to_value), deadline)
}

// Include brackets, commas, IDs, counts, source-completeness metadata and up to
// 16 import summaries in the page budget. At most 20 decimal digits per integer.
const OUTLINE_ROWS_BYTES: usize = 16 * 1024 - 2560;

fn serialized_size(value: &serde_json::Value) -> Option<usize> {
    #[derive(Default)]
    struct CountBytes(usize);
    impl std::io::Write for CountBytes {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = CountBytes::default();
    serde_json::to_writer(&mut counter, value).ok()?;
    Some(counter.0)
}

fn prepare_outline_row(mut value: serde_json::Value) -> Option<(serde_json::Value, usize)> {
    let mut bytes = serialized_size(&value)?;
    if bytes > OUTLINE_ROWS_BYTES {
        // Exact IDs still address the full source item. Never abbreviate a
        // link into a path that looks valid but points somewhere else.
        let fields = value.as_object_mut()?;
        for (name, flag, limit) in [
            ("name", "name_truncated", 384),
            ("qualified_name", "qualified_name_truncated", 768),
        ] {
            if let Some(serde_json::Value::String(text)) = fields.get_mut(name)
                && text.len() > limit
            {
                text.truncate(text.floor_char_boundary(limit));
                fields.insert(flag.into(), true.into());
            }
        }
        bytes = serialized_size(&value)?;
        if bytes > OUTLINE_ROWS_BYTES {
            let fields = value.as_object_mut()?;
            let path = fields.shift_remove("linked_path");
            let candidates = fields.shift_remove("linked_path_candidates");
            if path.is_some() || candidates.is_some() {
                fields.insert("linked_paths_truncated".into(), true.into());
            }
            bytes = serialized_size(&value)?;
        }
    }
    (bytes <= OUTLINE_ROWS_BYTES).then_some((value, bytes))
}

fn outline_pages(
    total_items: usize,
    items: impl Iterator<Item = serde_json::Result<serde_json::Value>>,
    deadline: Instant,
) -> Option<Vec<ToolProjectionSection>> {
    let mut items = items.map(|item| prepare_outline_row(item.ok()?)).peekable();
    let mut sections = Vec::new();
    let mut start = 0;
    loop {
        let mut page = Vec::new();
        let mut bytes = 0usize;
        while page.len() < 64 {
            if Instant::now() >= deadline {
                return None;
            }
            let Some(row) = items.peek() else { break };
            let (_, row_bytes) = row.as_ref()?;
            let total_bytes = bytes + *row_bytes + (!page.is_empty() as usize);
            if total_bytes > OUTLINE_ROWS_BYTES {
                break;
            }
            bytes = total_bytes;
            let (row, _) = items.next()??;
            page.push(row);
        }
        let end = start + page.len();
        let next = (end < total_items).then(|| format!("outline:{end}"));
        let mut value = serde_json::Map::new();
        value.insert("items".into(), serde_json::Value::Array(page));
        value.insert("total_items".into(), total_items.into());
        value.insert("next".into(), next.clone().into());
        value.insert("parse_complete".into(), true.into());
        sections.push(ToolProjectionSection {
            id: if start == 0 {
                "outline".into()
            } else {
                format!("outline:{start}")
            },
            value: Some(serde_json::Value::Object(value)),
            exact_bytes: 0,
            inclusion: ToolProjectionInclusion::Directory,
            canonical_range: None,
            children: next.into_iter().collect(),
            recovery_chunk_bytes: None,
        });
        if end == total_items {
            return (Instant::now() < deadline).then_some(sections);
        }
        start = end;
    }
}

