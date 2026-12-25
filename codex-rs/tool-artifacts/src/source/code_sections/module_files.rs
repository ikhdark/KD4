//! Owns where the file of a Rust `mod` declaration may be.

use std::collections::HashMap;

use super::WalkedSource;
use super::outline_budget::OutlineBudget;
use super::rust_attributes::ModulePath;
use super::rust_attributes::module_directories;

#[derive(Default)]
pub(super) struct LinkedModule {
    pub(super) linked_path: Option<String>,
    pub(super) linked_path_candidates: Vec<String>,
    pub(super) module_candidate_group_size: usize,
    pub(super) module_discovery_incomplete: bool,
}

/// Inline modules seen so far; their paths decide where nested files are.
#[derive(Default)]
pub(super) struct ModuleFiles {
    inline_module_paths: HashMap<usize, ModulePath>,
}

impl ModuleFiles {
    pub(super) fn remember_inline(&mut self, node: tree_sitter::Node<'_>, module_path: ModulePath) {
        self.inline_module_paths.insert(node.id(), module_path);
    }

    /// Return None when the deadline or the outline budget ends the walk.
    pub(super) fn locate(
        &self,
        walked: WalkedSource<'_>,
        node: tree_sitter::Node<'_>,
        name: &str,
        module_path: &ModulePath,
        budget: &mut OutlineBudget<'_>,
    ) -> Option<LinkedModule> {
        let WalkedSource { path, source, deadline, .. } = walked;
        let mut linked_path_candidates = Vec::new();
        let mut linked_path = None;
        let mut module_candidate_group_size = 0;
        let mut module_discovery_incomplete = false;
        let explicit = match module_path {
            ModulePath::Conventional => Some(None),
            ModulePath::Explicit(value) => Some(Some(value)),
            ModulePath::Unknown => None,
        };
        let bases = if let Some(explicit) = explicit {
            module_directories(path, node, source, explicit.is_none(), &self.inline_module_paths, deadline)?
        } else {
            None
        };
        if let Some((bases, explicit)) = bases.zip(explicit) {
            if let Some(value) = explicit {
                module_candidate_group_size = 1;
                for base in bases {
                    budget.charge(base.as_os_str().len().saturating_add(value.len()).saturating_add(2))?;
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
                    budget.charge((base.as_os_str().len() + name.len() + 10).saturating_mul(2))?;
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
        Some(LinkedModule {
            linked_path,
            linked_path_candidates,
            module_candidate_group_size,
            module_discovery_incomplete,
        })
    }
}
