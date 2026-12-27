//! Scope mandatory consumer execution and its admissible workload locations to KD4.

use super::RuntimeGap;
use codex_verification::ledger::Ledger;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use codex_git_utils::get_git_repo_root;
use codex_utils_absolute_path::paths_match_after_normalization;

pub(super) struct Harness(Option<PathBuf>);

impl Harness {
    pub(super) fn discover(cwd: &Path) -> Self {
        // Neither a directory name, shared AGENTS.md nor the running binary
        // identifies a harness checkout. Linked worktrees have their own roots.
        Self(get_git_repo_root(cwd).filter(|root| {
            root.join("codex-rs/verification/Cargo.toml").is_file()
                && root
                    .join("scripts/build/cargo-fixes/kd4_observation.rs")
                    .is_file()
        }))
    }

    pub(super) fn active(&self) -> bool {
        self.0.is_some()
    }

    pub(super) fn owns(&self, path: &Path) -> bool {
        self.0.as_ref().is_some_and(|root| {
            get_git_repo_root(path)
                .is_some_and(|owner| paths_match_after_normalization(owner, root))
        })
    }

    // Workload location is a scope restriction, never execution evidence.
    fn accepts_workdir(&self, workdir: &Path) -> bool {
        let Some(root) = &self.0 else { return false };
        let Ok(dir) = workdir.canonicalize() else {
            return false;
        };
        let Ok(base) = root.canonicalize() else {
            return false;
        };
        dir.starts_with(base.join(".local/scratch"))
            || base.parent().is_some_and(|parent| {
                ["KDB", "KDR"]
                    .iter()
                    .any(|project| dir.starts_with(parent.join(project)))
            })
    }

    pub(super) async fn gap<F: Future<Output = Option<String>>>(
        &self,
        ledger: &Ledger,
        mut sources: BTreeSet<PathBuf>,
        mut removed: BTreeSet<PathBuf>,
        checksum: impl Fn(String) -> F,
    ) -> Option<RuntimeGap> {
        let root = self.0.as_ref()?;
        let required_sources = sources.clone();
        let required_removed = removed.clone();
        ledger
            .reconcile_sources(
                &mut sources,
                &mut removed,
                |dir| self.accepts_workdir(dir),
                checksum,
            )
            .await;
        if sources.is_empty() && removed.is_empty() {
            return None;
        }
        Some(RuntimeGap::Uncovered {
            root: root.clone(),
            verified_sources: required_sources.difference(&sources).cloned().collect(),
            verified_removed: required_removed.difference(&removed).cloned().collect(),
            sources,
            removed,
        })
    }
}
