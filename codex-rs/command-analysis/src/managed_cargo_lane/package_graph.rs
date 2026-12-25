//! Owns reading packages from a Cargo workspace: names, members and local dependency edges.

use std::path::Path;
use std::path::PathBuf;

pub(super) const GRAPH_MAX_FILES: usize = 1024;
pub(super) const GRAPH_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Bounds the paths that one resolution may look at.
pub(super) struct PathBudget {
    entries_left: usize,
    bytes_left: usize,
}

impl Default for PathBudget {
    fn default() -> Self {
        Self { entries_left: 16_384, bytes_left: 16 * 1024 * 1024 }
    }
}

impl PathBudget {
    pub(super) fn charge(&mut self, path: &Path) -> Option<()> {
        self.entries_left = self.entries_left.checked_sub(1)?;
        self.bytes_left = self.bytes_left.checked_sub(path.as_os_str().len())?;
        Some(())
    }
}

/// The root manifest that a package can inherit dependencies from.
#[derive(Clone, Copy)]
pub(super) struct WorkspaceManifest<'a> {
    pub(super) root: &'a Path,
    pub(super) doc: &'a toml::Value,
}

impl<'a> WorkspaceManifest<'a> {
    pub(super) fn dependencies(self) -> Option<&'a toml::Value> {
        self.doc.get("workspace")?.get("dependencies")
    }

    /// Directories of the packages that `doc`, the manifest in `directory`, names
    /// by path for any target platform. `None` when an inherited dependency is not declared.
    pub(super) fn local_dependencies(
        self,
        doc: &toml::Value,
        directory: &Path,
        include_dev: bool,
    ) -> Option<Vec<PathBuf>> {
        let mut found = Vec::new();
        let mut tables = vec![doc];
        if let Some(targets) = doc.get("target").and_then(toml::Value::as_table) { tables.extend(targets.values()); }
        for table in tables {
            for kind in ["dependencies", "build-dependencies", "dev-dependencies"] {
                if kind == "dev-dependencies" && !include_dev { continue; }
                let Some(dependencies) = table.get(kind).and_then(toml::Value::as_table) else { continue; };
                for (name, dependency) in dependencies {
                    let inherited = dependency.get("workspace").and_then(toml::Value::as_bool) == Some(true);
                    let value = if inherited { self.dependencies().and_then(|deps| deps.get(name))? } else { dependency };
                    if let Some(path) = value.get("path").and_then(toml::Value::as_str) {
                        found.push((if inherited { self.root } else { directory }).join(path));
                    }
                }
            }
        }
        Some(found)
    }
}
pub(super) fn package_name(doc: &toml::Value) -> Option<&str> {
    doc.get("package")?.get("name")?.as_str()
}

enum MemberComponent<'a> {
    Literal(&'a std::ffi::OsStr),
    Pattern(glob::Pattern),
    Recursive,
}

/// Offer the manifest of each path that `member` names to `matches`, and stop at
/// the first one it accepts. A visitor that accepts none sees them all.
pub(super) fn find_workspace_member(
    workspace: &Path,
    member: &str,
    charge: &mut impl FnMut(&Path) -> Option<()>,
    matches: &mut impl FnMut(&Path) -> bool,
) -> Option<Option<PathBuf>> {
    if !member.contains(['*', '?', '[']) {
        let manifest = workspace.join(member).join("Cargo.toml");
        charge(&manifest)?;
        return Some(matches(&manifest).then_some(manifest));
    }
    // Validate the complete expression, including placement of recursive **.
    glob::Pattern::new(member).ok()?;
    let components = Path::new(member).components().map(|component| {
        let value = component.as_os_str();
        let text = value.to_str()?;
        Some(match text {
            "**" => MemberComponent::Recursive,
            text if text.contains(['*', '?', '[']) => MemberComponent::Pattern(glob::Pattern::new(text).ok()?),
            _ => MemberComponent::Literal(value),
        })
    }).collect::<Option<Vec<_>>>()?;
    // glob::glob buffers/sorts directory entries before yielding a match.
    // Charge entries as they are read (even if they do not match), and stop
    // as soon as the package is found rather than materializing the glob.
    walk_member_glob(workspace, &components, 0, charge, matches)
}

fn walk_member_glob(
    directory: &Path,
    components: &[MemberComponent<'_>],
    depth: usize,
    charge: &mut impl FnMut(&Path) -> Option<()>,
    matches: &mut impl FnMut(&Path) -> bool,
) -> Option<Option<PathBuf>> {
    if depth >= 128 { return None; }
    let Some((component, rest)) = components.split_first() else {
        let manifest = directory.join("Cargo.toml");
        charge(&manifest)?;
        return Some(matches(&manifest).then_some(manifest));
    };
    if let MemberComponent::Literal(part) = component {
        let directory = directory.join(part);
        charge(&directory)?;
        return walk_member_glob(&directory, rest, depth + 1, charge, matches);
    }
    if matches!(component, MemberComponent::Recursive)
        && let Some(found) = walk_member_glob(directory, rest, depth + 1, charge, matches)?
    {
        return Some(Some(found));
    }
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Some(None),
        Err(_) => return None,
    };
    for entry in entries {
        let entry = entry.ok()?;
        let path = entry.path();
        charge(&path)?;
        if let MemberComponent::Pattern(pattern) = component
            && !pattern.matches_path(Path::new(&entry.file_name()))
        {
            continue;
        }
        if !path.is_dir() { continue; }
        let next = if matches!(component, MemberComponent::Recursive) { components } else { rest };
        if let Some(found) = walk_member_glob(&path, next, depth + 1, charge, matches)? {
            return Some(Some(found));
        }
    }
    Some(None)
}
