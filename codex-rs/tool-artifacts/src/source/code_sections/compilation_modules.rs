//! Owns the module files that one compiled source declares.

use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use super::WalkPurpose;
use super::parsing::parse_source;
use super::walk_items;

/// Module links derived without evaluating cfg or expanding macros. Syntax
/// recovery and unresolved path attributes are separate knowledge gaps.
#[derive(Clone)]
pub struct CompilationModulePaths {
    pub paths: Vec<PathBuf>,
    /// Named for exact edit matching only; never follow these as Rust modules.
    pub embedded: Vec<PathBuf>,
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
    let filename = path.to_string_lossy();
    let tree = parse_source(&filename, source, deadline)?;
    let mut items = Vec::new();
    let mut embedded = Vec::new();
    let syntax_complete = walk_items(
        &filename, source, "compilation-input", deadline, &tree,
        WalkPurpose::Compilation(&mut embedded), |item, _, _| items.push(item),
    )?;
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
        embedded,
        syntax_complete,
        discovery_complete,
    })
}
