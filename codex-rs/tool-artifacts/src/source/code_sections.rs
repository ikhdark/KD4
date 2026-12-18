//! On-demand source parsing shared by structure selectors and patch advisories.
//! No cache, filesystem traversal, or macro expansion belongs in the parser.
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use serde::Serialize;

mod existing_test_changes;
mod projections;
mod rust_attributes;
mod syntax_advisories;

pub(super) use projections::{code_outline_sections, item_sections, outline_sections};
use rust_attributes::{ModulePath, RustPrefix, module_directories};
pub use syntax_advisories::{javascript_extra_closer, syntax_regression};

pub use existing_test_changes::ExistingTestAnalysisGap;
pub use existing_test_changes::existing_tests_changed;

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
    // Keep search_files' enclosing admission in sync with
    // code-mode-runtime/src/runtime/globals/orchestration/search/search_hydration.js.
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
