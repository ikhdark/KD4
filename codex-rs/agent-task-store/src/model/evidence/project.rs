use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use codex_file_system::{ExecutorFileSystem, FileSystemSandboxContext, WalkEntryKind, WalkFilters, WalkOptions};
use codex_protocol::validation::NativeValidation;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;

impl super::NativeCommandResult {
    /// Bind the complete declared project tree, not just a list of files that
    /// happened to exist on the first pass. A new source must invalidate proof.
    pub async fn project_operands(
        argv: &[String], fs: &dyn ExecutorFileSystem, sandbox: Option<&FileSystemSandboxContext>,
        repository: &Path,
    ) -> Option<BTreeSet<PathBuf>> {
        let (manifest, generated, script) = match NativeValidation::parse(argv)? {
            NativeValidation::Syntax(_) => return None,
            NativeValidation::Cargo(path) => (path, "target", None),
            NativeValidation::TypeScript { config, script } => (config, "node_modules", script),
        };
        let root = manifest.parent()?;
        if !root.starts_with(repository) || script.is_some_and(|s| !s.starts_with(repository)) {
            return None;
        }
        let root = AbsolutePathBuf::from_absolute_path_checked(root).ok()?;
        let uri = PathUri::from_abs_path(&root);
        if fs.canonicalize(&uri, sandbox).await.ok()?.to_abs_path().ok()? != root { return None; }
        let filters = WalkFilters {
            exclude_directories: vec![".git".into(), generated.into()],
            ..Default::default()
        };
        let walk = fs.walk(&uri, WalkOptions {
            max_depth: 64, max_directories: 1024, max_entries: 1280,
            follow_directory_symlinks: false, summary_only: false, include_metadata: false,
            prune_hidden_directories: false, apply_gitignore: false, filters: filters.clone(),
        }, sandbox).await.ok()?;
        if !walk.no_follow_enforced || !walk.all_entries_classified || walk.gitignore_applied || walk.applied_filters.as_ref() != Some(&filters)
            || walk.truncated || !walk.errors.is_empty() || !walk.unexplored.is_empty()
            || walk.unexplored_omitted.unwrap_or_default() != 0
        {
            return None;
        }
        let mut paths = BTreeSet::new();
        for entry in walk.entries {
            if entry.kind == WalkEntryKind::Directory { continue; }
            let file = entry.path.to_abs_path().ok()?;
            if !file.as_path().starts_with(root.as_path()) || !paths.insert(file.to_path_buf()) {
                return None;
            }
        }
        if !paths.contains(manifest) { return None; }
        paths.extend(script.map(Path::to_path_buf));
        paths.insert(PathBuf::from(&argv[0]));
        if paths.len() > 256 { return None; }
        for path in &paths {
            let native = AbsolutePathBuf::from_absolute_path_checked(path).ok()?;
            let uri = PathUri::from_abs_path(&native);
            if fs.canonicalize(&uri, sandbox).await.ok()?.to_abs_path().ok()? != native {
                return None;
            }
        }
        Some(paths)
    }
}
