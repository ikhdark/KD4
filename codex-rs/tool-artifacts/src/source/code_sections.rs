//! On-demand source parsing shared by structure selectors and patch advisories.
//! No cache, filesystem traversal, or macro expansion belongs in the parser.
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use serde::Serialize;

use super::structural_metrics::{CacheRejection, Mode};

mod compilation_modules;
mod existing_test_changes;
mod item_kind;
mod language;
mod module_files;
pub(super) mod outline_budget;
mod parsing;
mod powershell;
mod projections;
mod qualified_name;
mod rust_attributes;
mod rust_includes;
mod syntax_advisories;

pub(super) use projections::{code_outline_sections, item_sections, outline_sections};
use rust_attributes::{ModulePath, RustPrefix};
pub use syntax_advisories::{javascript_extra_closer, syntax_regression};

pub use existing_test_changes::ExistingTestAnalysisGap;
pub use existing_test_changes::existing_tests_changed;
pub use compilation_modules::CompilationModulePaths;
pub use compilation_modules::compilation_module_paths;
pub(super) use language::is_powershell;
pub(super) use language::source_language;
use frontend_bindings::javascript_statement;
use item_kind::item_kind;
use language::SourceKind;
use language::has_extension;
use language::is_javascript;
use language::source_kind;
use module_files::LinkedModule;
use module_files::ModuleFiles;
use outline_budget::OutlineBudget;
use parsing::parse_observed;
use parsing::parse_source;
use parsing::reparse_observed;
use parsing::reparse_source;
use qualified_name::ItemIdentity;
use qualified_name::NamedItem;
use qualified_name::OwnerNames;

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

/// What every step of one walk reads.
#[derive(Clone, Copy)]
struct WalkedSource<'s> {
    path: &'s str,
    source: &'s str,
    language: SourceKind,
    selecting: bool,
    deadline: Instant,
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
    let language = source_kind(path)?;
    let walked = WalkedSource { path, source, language, selecting, deadline };
    let rust = language == SourceKind::Rust;
    let javascript = language.is_javascript();
    let shell = language == SourceKind::PowerShell;
    let mut owners = OwnerNames::default();
    let complete = !tree.root_node().has_error();
    // Charge owned identities before materialization, including repeated
    // ancestor prefixes. Cache admission happens later and cannot bound this.
    let (limit, mut traversal) = if let Some(metrics) = metrics {
        (Some(&mut metrics.limit), Some((
            metrics.nodes.insert(0), metrics.depth.insert(0),
            metrics.errors.insert(0), metrics.missing.insert(0),
        )))
    } else {
        (None, None)
    };
    let mut budget = OutlineBudget::new(limit);
    let mut module_files = ModuleFiles::default();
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
                rust_includes::collect(node, source, Path::new(path), deadline, paths, |bytes| budget.charge(bytes))?;
            }
        }
        let declaration = if shell {
            powershell::declaration(node, source, deadline)
        } else {
            None
        };
        let kind = item_kind(node, language, selecting, declaration);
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
            budget.charge(512 + name.len().saturating_mul(2))?;
            let name = name.to_owned();
            let mut syntax_error = extent.has_error() || declaration.is_some_and(|item| item.header_error);
            let ItemIdentity {
                qualified_name,
                generic_alias,
                trait_method_alias,
                owner_syntax_error,
                mut in_test_context,
                mut in_test_cfg,
            } = owners.identify(
                walked,
                NamedItem { node, depth: cursor.depth(), kind, name: &name, enclosure_only, declaration },
                &mut budget,
            )?;
            syntax_error |= owner_syntax_error;
            in_test_context |= prefix.test_cfg;
            in_test_cfg |= prefix.test_cfg;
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
            let mut linked = LinkedModule::default();
            if rust && kind == "mod" {
                if body.is_some() {
                    module_files.remember_inline(node, module_path);
                } else {
                    linked = module_files.locate(walked, node, &name, &module_path, &mut budget)?;
                }
            }
            // Bound outline metadata; the complete signature remains in the exact section.
            let signature_limit = signature.floor_char_boundary(512);
            in_test_context |= is_test;
            owners.remember_test_context(node, in_test_context, in_test_cfg);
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
                linked_path: linked.linked_path,
                linked_path_candidates: linked.linked_path_candidates,
                module_candidate_group_size: linked.module_candidate_group_size,
                module_discovery_incomplete: linked.module_discovery_incomplete,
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
