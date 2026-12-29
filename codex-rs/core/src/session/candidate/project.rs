//! Which changed files of a turn have to run, and the checkout that its workers' edits end up in.

use super::runnable::holds_program_code;
use codex_verification::runs::NotRun;
use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

use codex_agent_task_store::Assignment;
use codex_agent_task_store::StoreResult;
use codex_agent_task_store::repository_lineage_id;
use codex_git_utils::get_git_repo_root;
use codex_shell_command::launch::TestMarkers;
use codex_shell_command::launch::is_test_path;
use codex_utils_absolute_path::paths_match_after_normalization;

/// Written by KD4's schema exporter from Rust types. No program contains these files. The types
/// they come from have to run in their own files.
const EXPORTED_SCHEMA: &str = "codex-rs/app-server-protocol/schema";
/// Folders outside of any repository that hold nothing to keep.
const THROWAWAY: &[&str] = &["scratch", "temp", "tmp"];

pub(super) struct Project {
    folder: PathBuf,
    /// The repository of the folder, if it has one.
    root: Option<PathBuf>,
    is_harness: bool,
}

impl Project {
    pub(super) fn discover(folder: &Path) -> Self {
        let root = get_git_repo_root(folder);
        // Neither a directory name, shared AGENTS.md nor the running binary
        // identifies a KD4 checkout. Linked worktrees have their own roots.
        let is_harness = root.as_ref().is_some_and(|root| {
            root.join("codex-rs/verification/Cargo.toml").is_file()
                && root.join("scripts/build/cargo-fixes/kd4_observation.rs").is_file()
        });
        Self { folder: folder.to_path_buf(), root, is_harness }
    }

    pub(super) fn is_harness(&self) -> bool {
        self.is_harness
    }

    /// Files are named from here.
    pub(super) fn root(&self) -> &Path {
        self.root.as_deref().unwrap_or(&self.folder)
    }

    /// Whether the file is work to keep and code that can run, in this project or anywhere else.
    /// Reads the file, so call it on a blocking thread.
    pub(super) fn has_to_run(&self, path: &Path) -> bool {
        let is_exported = path.ancestors().any(|folder| folder.ends_with(EXPORTED_SCHEMA));
        let repository = get_git_repo_root(path);
        // A folder above the repository says nothing about the file.
        let relative = path.strip_prefix(repository.as_deref().unwrap_or(&self.folder));
        (repository.is_some() || relative.is_ok() || !is_throwaway(path))
            && !is_exported
            && !is_test(path, relative.unwrap_or(path))
            && holds_program_code(path)
    }

    /// Where the edits of a worker are merged, if it worked in another worktree of this
    /// repository. All others edit the files that count themselves. Compares the admitted root
    /// and lineage, not what now lies at that path: a worktree that was removed after its merge
    /// would resolve to the repository around it.
    pub(super) fn merges(&self, worker_root: &Path, assignment: &Assignment) -> StoreResult<Option<&Path>> {
        let Some(root) = &self.root else { return Ok(None) };
        let is_elsewhere = !paths_match_after_normalization(worker_root, root)
            && repository_lineage_id(root)? == assignment.repository_id;
        Ok(is_elsewhere.then_some(root.as_path()))
    }
}

fn is_throwaway(path: &Path) -> bool {
    let is_temporary = |part: std::path::Component<'_>| {
        let name = part.as_os_str().to_string_lossy().to_ascii_lowercase();
        name.starts_with('.') || THROWAWAY.contains(&name.as_str())
    };
    path.starts_with(std::env::temp_dir()) || path.components().any(is_temporary)
}

/// A Rust file that is named like a test can be about tests and hold none.
fn is_test(path: &Path, relative: &Path) -> bool {
    let holds_tests = || {
        let source = std::fs::read_to_string(path);
        source.is_ok_and(|source| {
            TestMarkers::in_source(&path.to_string_lossy(), &source).add_tests_to(TestMarkers::default())
        })
    };
    let is_rust = path.extension().is_some_and(|extension| extension == "rs");
    is_test_path(&relative.to_string_lossy()) && (!is_rust || !path.exists() || holds_tests())
}

/// Without the files that their repository ignores, such as throwaway programs. A turn that
/// works in an ignored folder means the files there.
pub(super) async fn without_ignored(project: &Project, files: Vec<NotRun>) -> Vec<NotRun> {
    let mut by_repository = BTreeMap::<Option<PathBuf>, Vec<NotRun>>::new();
    for file in files {
        by_repository.entry(get_git_repo_root(&file.edit.path)).or_default().push(file);
    }
    let mut kept = Vec::new();
    for (root, files) in by_repository {
        let Some(root) = root else {
            kept.extend(files);
            continue;
        };
        let name = |path: &Path| path.strip_prefix(&root).unwrap_or(path).to_string_lossy().replace('\\', "/");
        let folder = Some(name(&project.folder)).filter(|folder| !folder.is_empty());
        let names = files.iter().map(|file| name(&file.edit.path)).chain(folder.clone()).collect();
        let ignored = codex_git_utils::ignored_paths(root.clone(), names).await.unwrap_or_default();
        let works_there = folder.is_some_and(|folder| ignored.contains(&folder));
        kept.extend(files.into_iter().filter(|file| works_there || !ignored.contains(&name(&file.edit.path))));
    }
    kept
}
