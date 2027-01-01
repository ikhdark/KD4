//! Owns which local packages a Cargo build compiles, starting from the selected ones.

use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;

use codex_utils_absolute_path::AbsolutePathBuf;

use super::configuration::resolved;
use super::configuration::workspace_excluded;
use super::configuration::workspace_paths;
use super::package_graph::LockedPackages;
use super::package_graph::Manifests;
use super::package_graph::PathBudget;
use super::package_graph::WorkspaceManifest;
use super::package_graph::inherits_dependency;
use super::package_graph::local_overrides;
use super::package_graph::package_name;

#[derive(Default)]
pub(super) struct LocalPackages {
    /// Resolved folders.
    pub(super) directories: BTreeSet<PathBuf>,
    names: BTreeSet<String>,
    /// What these packages declare. A lock file can be older than the declaration.
    dependencies: BTreeSet<String>,
}

impl LocalPackages {
    /// The packages of the manifests in `selected` and every local package they can reach.
    /// `workspace` is the one that Cargo was launched in: only its overrides apply, but a
    /// path can lead into another workspace. `None` when a manifest leaves the scope open.
    pub(super) fn reached_from(
        selected: Vec<PathBuf>,
        include_dev: bool,
        workspace: WorkspaceManifest<'_>,
        manifests: &mut Manifests,
        paths: &mut PathBudget,
    ) -> Option<Self> {
        let mut reached = Self::default();
        reached.follow(selected, include_dev, manifests, paths)?;
        let overrides = reached.overrides(workspace, manifests);
        reached.follow(overrides, /*include_dev*/ false, manifests, paths)?;
        Some(reached)
    }

    fn follow(
        &mut self,
        selected: Vec<PathBuf>,
        include_dev: bool,
        manifests: &mut Manifests,
        paths: &mut PathBudget,
    ) -> Option<()> {
        let mut pending = selected.into_iter().map(|path| (path, include_dev)).collect::<VecDeque<_>>();
        while let Some((manifest, include_dev)) = pending.pop_front() {
            let identity = resolved(&manifest).ok()?;
            if !self.directories.insert(identity.parent()?.to_path_buf()) { continue; }
            // Like Cargo, look around the path as written, not around the target of a link.
            let manifest = AbsolutePathBuf::from_absolute_path_checked(&manifest)
                .map_or(identity, |path| path.to_path_buf());
            let directory = manifest.parent()?;
            let doc = manifests.read(&manifest).ok()?;
            self.names.extend(package_name(&doc).map(str::to_owned));
            let root = if inherits_dependency(&doc, include_dev) {
                inherited_root(&manifest, &doc, manifests)?
            } else {
                directory.to_path_buf()
            };
            let root_doc = manifests.read(&root.join("Cargo.toml")).ok()?;
            let workspace = WorkspaceManifest { root: &root, doc: &root_doc };
            self.dependencies.extend(workspace.dependency_names(&doc, include_dev));
            for dependency in workspace.local_dependencies(&doc, directory, include_dev)? {
                let path = dependency.join("Cargo.toml");
                paths.charge(&path)?;
                pending.push_back((path, false));
            }
        }
        Some(())
    }

    /// Manifests of the overrides that the packages found so far can compile.
    fn overrides(&self, workspace: WorkspaceManifest<'_>, manifests: &mut Manifests) -> Vec<PathBuf> {
        let mut overrides = local_overrides(workspace.doc).peekable();
        if overrides.peek().is_none() {
            return Vec::new();
        }
        let lock = manifests.read(&workspace.root.join("Cargo.lock")).ok();
        let locked = lock.as_deref().and_then(|lock| LockedPackages::read(lock, &self.names, &self.dependencies));
        overrides
            .filter(|(name, _)| locked.as_ref().is_none_or(|locked| locked.can_reach(name)))
            .map(|(_, path)| workspace.root.join(path).join("Cargo.toml"))
            .collect()
    }
}

/// The root that a package inherits its dependencies from. Cargo takes the nearest workspace
/// around the package that does not exclude it, whether or not its `members` name the package.
fn inherited_root(manifest: &Path, doc: &toml::Value, manifests: &mut Manifests) -> Option<PathBuf> {
    let directory = manifest.parent()?;
    if let Some(path) = doc.get("package").and_then(|package| package.get("workspace")) {
        return Some(directory.join(path.as_str()?));
    }
    for ancestor in directory.ancestors() {
        let Some(root) = manifests.read_in(ancestor)? else { continue };
        let Some(table) = root.get("workspace") else { continue };
        let members = workspace_paths(table, "members")?;
        if !workspace_excluded(ancestor, manifest, &members, &workspace_paths(table, "exclude")?) {
            return Some(ancestor.to_path_buf());
        }
    }
    None
}
