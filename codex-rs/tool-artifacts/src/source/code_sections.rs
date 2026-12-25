//! On-demand source parsing shared by structure selectors and patch advisories.
//! No cache, filesystem traversal, or macro expansion belongs in the parser.
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use serde::Serialize;

use super::structural_metrics::{CacheRejection, Limit, Mode};

mod compilation_modules;
mod existing_test_changes;
mod language;
mod parsing;
mod powershell;
mod projections;
mod rust_attributes;
mod rust_includes;
mod syntax_advisories;

pub(super) use projections::{code_outline_sections, item_sections, outline_sections};
use rust_attributes::{ModulePath, RustPrefix, module_directories};
pub use syntax_advisories::{javascript_extra_closer, syntax_regression};

pub use existing_test_changes::ExistingTestAnalysisGap;
pub use existing_test_changes::existing_tests_changed;
pub use compilation_modules::CompilationModulePaths;
pub use compilation_modules::compilation_module_paths;
pub(super) use language::is_powershell;
pub(super) use language::source_language;
use frontend_bindings::javascript_statement;
use language::SourceKind;
use language::has_extension;
use language::is_javascript;
use language::source_kind;
use parsing::parse_observed;
use parsing::parse_source;
use parsing::reparse_observed;
use parsing::reparse_source;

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
    /// The item or an owner header used for its qualified identity has errors.
    pub syntax_error: bool,
    /// Preserve the written generic target as well as the short inherent owner.
    #[serde(skip)]
    pub generic_alias: Option<String>,
    /// Short spelling without the trait qualification.
    #[serde(skip)]
    pub trait_method_alias: Option<String>,
    #[serde(skip)]
    pub start: usize,
    #[serde(skip)]
    pub header_end: usize,
    #[serde(skip)]
    pub end: usize,
}

impl CodeItem {
    pub(super) fn is_import(&self) -> bool {
        matches!(self.kind, "use" | "import")
    }
}

mod frontend_bindings;

/// Index the whole file, reusing the earlier `basis` tree and its exact text
/// when safe. Return the new tree for the next version.
pub(super) fn parse_with_basis(
    path: &str,
    source: &str,
    sha256: &str,
    deadline: Instant,
    basis: Option<(&str, &tree_sitter::Tree)>,
    metrics: &mut super::structural_metrics::Observation,
) -> Option<(Vec<CodeItem>, bool, tree_sitter::Tree)> {
    let started = Instant::now();
    let incremental = basis
        .and_then(|(old_source, old_tree)| {
            reparse_observed(path, old_source, old_tree, source, deadline, Some(metrics))
        });
    let reused = incremental.is_some();
    metrics.reused = Some(reused);
    let tree = incremental.or_else(|| parse_observed(path, source, deadline, Some(metrics)));
    // Includes edit preparation and any discarded incremental attempt, not parser initialization.
    metrics.parse_ns = Some((started.elapsed().as_nanos() as u64).saturating_sub(metrics.init_ns.unwrap_or(0)));
    if tree.is_some() {
        let mode = if reused { Mode::Incremental } else { Mode::Full };
        metrics.mode = Some(mode.label().into());
    }
    let tree = tree?;
    let mut items = Vec::new();
    let started = Instant::now();
    let complete = walk_items(path, source, sha256, deadline, &tree, WalkPurpose::Selection(metrics), |item, _, _| {
        items.push(item);
    });
    metrics.index_ns = Some(started.elapsed().as_nanos() as u64);
    if complete.is_none() {
        metrics.cache_rejection = Some(CacheRejection::IndexUnavailable.label().into());
    }
    Some((items, complete?, tree))
}

fn index_tree<'tree>(
    path: &str,
    source: &str,
    sha256: &str,
    deadline: Instant,
    tree: &'tree tree_sitter::Tree,
    emit_item: impl FnMut(CodeItem, tree_sitter::Node<'tree>, Option<tree_sitter::Node<'tree>>),
) -> Option<bool> {
    walk_items(path, source, sha256, deadline, tree, WalkPurpose::Items, emit_item)
}

enum WalkPurpose<'a> {
    Items,
    Selection(&'a mut super::structural_metrics::Observation),
    Compilation(&'a mut Vec<PathBuf>),
}

fn walk_items<'tree>(
    path: &str,
    source: &str,
    sha256: &str,
    deadline: Instant,
    tree: &'tree tree_sitter::Tree,
    purpose: WalkPurpose<'_>,
    mut emit_item: impl FnMut(CodeItem, tree_sitter::Node<'tree>, Option<tree_sitter::Node<'tree>>),
) -> Option<bool> {
    let (metrics, mut embedded) = match purpose {
        WalkPurpose::Items => (None, None),
        WalkPurpose::Selection(metrics) => (Some(metrics), None),
        WalkPurpose::Compilation(paths) => (None, Some(paths)),
    };
    let mut test_end = 0;
    let selecting = metrics.is_some();
    let kind = source_kind(path)?;
    let rust = kind == SourceKind::Rust;
    let typescript = kind.is_typescript();
    let javascript = kind.is_javascript();
    let shell = kind == SourceKind::PowerShell;
    // Borrow names along the current traversal path. PowerShell blocks need
    // no parent rewalk or inference about runtime command visibility.
    let mut shell_owners: Vec<(u32, powershell::Declaration<'_>)> = Vec::new();
    let complete = !tree.root_node().has_error();
    // Charge owned identities before materialization, including repeated
    // ancestor prefixes. Cache admission happens later and cannot bound this.
    let mut remaining_outline_bytes = 8 * 1024 * 1024_usize;
    let (mut limit, mut traversal) = if let Some(metrics) = metrics {
        (Some(&mut metrics.limit), Some((
            metrics.nodes.insert(0), metrics.depth.insert(0),
            metrics.errors.insert(0), metrics.missing.insert(0),
        )))
    } else {
        (None, None)
    };
    let mut charge = |bytes| {
        remaining_outline_bytes = remaining_outline_bytes.checked_sub(bytes).or_else(|| {
            if let Some(slot) = limit.as_deref_mut() {
                *slot = Some(Limit::OutlineBytes.label().into());
            }
            None
        })?;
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
        if let Some((nodes, depth, errors, missing)) = traversal.as_mut() {
            **nodes += 1;
            **depth = (**depth).max(cursor.depth() as u64);
            **errors += u64::from(node.is_error());
            **missing += u64::from(node.is_missing());
        }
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
        if let Some(paths) = embedded.as_deref_mut() {
            if prefix.test_cfg || prefix.test_attribute || prefix.parameterized_test {
                test_end = test_end.max(node.end_byte());
            } else if node.start_byte() >= test_end && node.kind() == "macro_invocation" {
                rust_includes::collect(node, source, Path::new(path), deadline, paths, &mut charge)?;
            }
        }
        let declaration = if shell {
            powershell::declaration(node, source, deadline)
        } else {
            None
        };
        let kind = match node.kind() {
            _ if shell => declaration.map(|item| item.kind),
            "function_item" | "function_signature_item" => Some("fn"),
            "struct_item" => Some("struct"),
            "enum_item" => Some("enum"),
            "enum_variant" if selecting && rust => Some("variant"),
            "import_statement" | "import_from_statement" | "future_import_statement"
                if selecting => Some("import"),
            "assignment" if selecting && !rust && !javascript
                && node.child_by_field_name("left").is_some_and(|left| left.kind() == "identifier")
                && node.parent().is_some_and(|stmt| stmt.kind() == "expression_statement"
                    && stmt.parent().is_some_and(|scope| scope.kind() == "module"
                        || scope.kind() == "block" && scope.parent().is_some_and(|owner|
                            owner.kind() == "class_definition"))) => Some("binding"),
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
            "property_signature" if typescript => Some("field"),
            "public_field_definition" if typescript =>
                frontend_bindings::kind(node).or(Some("field")),
            "interface_declaration" if typescript => Some("interface"),
            "type_alias_declaration" if typescript => Some("type"),
            "enum_declaration" if typescript => Some("enum"),
            "internal_module" | "module" if typescript && node.is_named() => Some("namespace"),
            "abstract_class_declaration" if typescript => Some("class"),
            "function_signature" if typescript => Some("function"),
            "method_signature" | "abstract_method_signature" if typescript => Some("method"),
            "class_declaration" if javascript => Some("class"),
            "method_definition" if javascript => Some("method"),
            "variable_declarator" | "pair" | "field_definition" | "assignment_expression"
                if javascript => frontend_bindings::kind(node),
            "arrow_function" | "function_expression" | "generator_function"
                if javascript && frontend_bindings::unbound(node) => Some("function_expression"),
            _ => None,
        };
        if let Some(kind) = kind {
            // A JavaScript binding's body belongs to its function or class value.
            let body = if javascript && matches!(node.kind(), "variable_declarator" | "pair"
                | "field_definition" | "public_field_definition" | "assignment_expression")
            {
                frontend_bindings::value(node).and_then(|value| {
                    if value.kind() == "object" { Some(value) } else { value.child_by_field_name("body") }
                })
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
            let signature_end = declaration.map_or_else(
                || body.map_or(node.end_byte(), |body| body.start_byte()),
                |item| item.header_end,
            );
            let mut start = declaration.map_or(extent.start_byte(), |item| item.start);
            let signature = source[start..signature_end].trim();
            let name = if let Some(item) = declaration {
                item.name
            } else {
                node.child_by_field_name("name")
                    .or_else(|| javascript.then(|| frontend_bindings::key(node)).flatten())
                    .or_else(|| (kind == "binding").then(|| node.child_by_field_name("left")).flatten())
                    .or_else(|| node.child_by_field_name("type"))
                    .map_or(kind, |name| &source[name.byte_range()])
            };
            charge(512 + name.len().saturating_mul(2))?;
            let name = name.to_owned();
            let mut qualifiers = Vec::new();
            let mut trait_alias = None;
            let mut generic_owner = None;
            let mut in_test_context = prefix.test_cfg;
            let mut in_test_cfg = prefix.test_cfg;
            let mut syntax_error = extent.has_error() || declaration.is_some_and(|item| item.header_error);
            let mut ancestor = if let Some(item) = declaration {
                let depth = cursor.depth();
                while shell_owners.last().is_some_and(|(owner_depth, _)| *owner_depth >= depth) {
                    shell_owners.pop();
                }
                for (_, owner) in shell_owners.iter().rev() {
                    charge(owner.name.len().saturating_add(1))?;
                    qualifiers.push(owner.name.to_owned());
                    syntax_error |= owner.header_error;
                }
                shell_owners.push((depth, item));
                None
            } else {
                node.parent()
            };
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
                ) || (kind == "variant" && parent.kind() == "enum_item")
                || typescript
                    && matches!(
                        parent.kind(),
                        "abstract_class_declaration"
                            | "interface_declaration"
                            | "type_alias_declaration"
                            | "internal_module"
                            | "module"
                    )
                    || javascript
                    && matches!(
                        parent.kind(),
                        "class_declaration"
                            | "function_declaration"
                            | "generator_function_declaration"
                            | "method_definition"
                            | "variable_declarator"
                            | "pair"
                            | "assignment_expression"
                            | "field_definition"
                            | "public_field_definition"
                    )
                {
                    if parent.has_error() {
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
                            .or_else(|| javascript.then(|| frontend_bindings::key(parent)).flatten())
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
                            if matches!(kind, "fn" | "type" | "const") && trait_alias.is_none() {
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
                        if selecting && parent.kind() == "impl_item" && owner.kind() == "generic_type"
                            && generic_owner.is_none()
                        {
                            generic_owner = Some((qualifiers.len(), owner.byte_range()));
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
            let mut generic_alias = None;
            if let Some((index, range)) = generic_owner {
                charge(qualifier_bytes.saturating_add(range.len()).saturating_add(name.len()))?;
                let position = qualifiers.len() - index - 2;
                let mut parts = qualifiers.iter().map(String::as_str).collect::<Vec<_>>();
                parts[position] = &source[range];
                generic_alias = Some(parts.join("::"));
            }
            let qualified_name = if enclosure_only || kind == "import" {
                String::new()
            } else {
                qualifiers.join(if rust { "::" } else { "." })
            };
            let mut start_line = declaration.map_or(extent.start_position().row + 1, |item| item.start_line);
            let is_test = if rust {
                kind == "mod" && name == "tests"
                    || prefix.test_attribute
                    || kind == "fn" && prefix.parameterized_test
            } else if javascript || shell {
                // Neither language uses Python's test naming convention.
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
            } else if !shell && let Some(parent) = node
                .parent()
                .filter(|parent| parent.kind() == "decorated_definition")
            {
                syntax_error |= parent.has_error();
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
                                charge(base.as_os_str().len().saturating_add(value.len()).saturating_add(2))?;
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
                                charge((base.as_os_str().len() + name.len() + 10).saturating_mul(2))?;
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
                definition_line: declaration.map_or_else(
                    || node.child_by_field_name("name").unwrap_or(node).start_position().row + 1,
                    |item| item.line,
                ),
                is_test,
                in_test_context,
                linked_path,
                linked_path_candidates,
                module_candidate_group_size,
                module_discovery_incomplete,
                in_test_cfg,
                syntax_error,
                generic_alias,
                trait_method_alias,
                start,
                header_end: signature_end,
                end: declaration.map_or(extent.end_byte(), |item| item.end),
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
