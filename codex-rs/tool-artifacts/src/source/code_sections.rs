//! On-demand source parsing shared by structure selectors and patch advisories.
//! No cache, filesystem traversal, or macro expansion belongs in the parser.
use std::time::Instant;

use serde::Serialize;

use super::structural_metrics::{CacheRejection, Mode};

mod existing_test_changes;
mod item_kind;
mod jsdoc;
mod language;
mod layout;
mod module_files;
pub(super) mod outline_budget;
mod parsing;
mod powershell;
mod projections;
mod qualified_name;
mod rust_attributes;
mod syntax_advisories;
mod typescript;

pub(super) use projections::{code_outline_sections, item_sections, outline_sections};
use rust_attributes::{ModulePath, RustPrefix};
pub use syntax_advisories::{javascript_extra_closer, syntax_regression, SyntaxAdvisories};

pub use existing_test_changes::existing_tests_changed;
pub use layout::executable_syntax;
pub use typescript::typescript_only_types;
pub(super) use language::is_powershell;
pub(super) use language::source_language;
use frontend_bindings::javascript_statement;
use item_kind::item_kind;
use jsdoc::LeadingDoc;
pub use language::SourceKind;
use language::has_extension;
use language::is_javascript;
pub use language::source_kind;
use module_files::LinkedModule;
use module_files::ModuleFiles;
use outline_budget::OutlineBudget;
use parsing::parse_observed;
pub use parsing::parse_source;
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
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    module_discovery_incomplete: bool,
    /// The item or an owner header used for its qualified identity has errors.
    pub syntax_error: bool,
    /// An inline JavaScript callback or call result within one line. It encloses that line
    /// only when no larger item does.
    #[serde(skip)]
    pub inline_value: bool,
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
    let complete = walk_items(path, source, sha256, deadline, &tree, Some(metrics), |item, _, _| {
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
    walk_items(path, source, sha256, deadline, tree, None, emit_item)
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

/// A walk with `metrics` serves item selection, which also names nested values.
fn walk_items<'tree>(
    path: &str,
    source: &str,
    sha256: &str,
    deadline: Instant,
    tree: &'tree tree_sitter::Tree,
    metrics: Option<&mut super::structural_metrics::Observation>,
    mut emit_item: impl FnMut(CodeItem, tree_sitter::Node<'tree>, Option<tree_sitter::Node<'tree>>),
) -> Option<bool> {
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
    let mut leading_doc = LeadingDoc::default();
    // Keep visible parents and inherited test scope in cursor order. Node::parent
    // otherwise searches down from the root for every level of every item.
    let mut ancestors: Vec<(tree_sitter::Node<'tree>, bool)> = Vec::new();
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
        if javascript {
            leading_doc.observe(node, source);
        }
        let declaration = if shell {
            powershell::declaration(node, source, deadline)
        } else {
            None
        };
        let kind = item_kind(node, language, selecting, declaration);
        let mut test_scope = false;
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
            } = owners.identify(
                walked,
                NamedItem { node, ancestors: &ancestors, kind, name: &name, enclosure_only, declaration },
                &mut budget,
            )?;
            syntax_error |= owner_syntax_error;
            in_test_context |= prefix.test_cfg;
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
            } else if javascript {
                if kind != "import" && let Some((byte, line)) = leading_doc.start_for(extent) {
                    start = byte;
                    start_line = line;
                }
            } else if !shell && let Some((parent, _)) = ancestors.last()
                .filter(|(parent, _)| parent.kind() == "decorated_definition")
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
            let end_line = extent.end_position().row + 1;
            let inline_value = javascript
                && matches!(kind, "function_expression" | "binding")
                && extent.start_position().row + 1 == end_line;
            // Bound outline metadata; the complete signature remains in the exact section.
            let signature_limit = signature.floor_char_boundary(512);
            in_test_context |= is_test;
            test_scope = in_test_context;
            emit_item(CodeItem {
                id: format!("code:{sha256}:{}", node.start_byte()),
                kind,
                name,
                qualified_name,
                signature: signature[..signature_limit].to_owned(),
                signature_truncated: signature_limit < signature.len(),
                start_line,
                end_line,
                definition_line: declaration.map_or_else(
                    || node.child_by_field_name("name").unwrap_or(node).start_position().row + 1,
                    |item| item.line,
                ),
                is_test,
                in_test_context,
                linked_path: linked.linked_path,
                linked_path_candidates: linked.linked_path_candidates,
                module_discovery_incomplete: linked.module_discovery_incomplete,
                syntax_error,
                inline_value,
                generic_alias,
                trait_method_alias,
                start,
                header_end: signature_end,
                end: declaration.map_or(extent.end_byte(), |item| item.end),
            }, node, body);
        }
        if cursor.goto_first_child() {
            ancestors.push((node, test_scope));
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
            ancestors.pop();
        }
    }
}
