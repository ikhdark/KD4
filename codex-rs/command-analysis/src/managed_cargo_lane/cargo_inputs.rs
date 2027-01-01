//! Owns which local packages and configuration files a Cargo command reads.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use codex_shell_command::launch::cargo_words;

use super::configuration::ConfigInputs;
use super::configuration::ConfigReadBudget;
use super::configuration::ConfigWalk;
use super::configuration::cargo_home;
use super::configuration::cargo_manifest;
use super::configuration::config_directories;
use super::configuration::read_config_override;
use super::configuration::read_discovered_config;
use super::configuration::resolved;
use super::configuration::workspace_excluded;
use super::configuration::workspace_paths;
use super::configuration::workspace_root;
use super::local_packages::LocalPackages;
use super::package_graph::Manifests;
use super::package_graph::PathBudget;
use super::package_graph::WorkspaceManifest;
use super::package_graph::find_workspace_member;
use super::package_graph::package_name;
use crate::launch::LaunchInputs;

/// The selected packages and the local packages they depend on, found with the manifest
/// and path rules that admission uses. Only manifests and configuration are opened.
pub(crate) fn cargo_inputs(
    args: &[String],
    cwd: &Path,
    environment: &HashMap<String, String>,
) -> Option<LaunchInputs> {
    let mut cwd = cwd.to_path_buf();
    let mut manifest = None;
    let mut packages = Vec::new();
    let mut config_overrides = Vec::new();
    let mut target_specs = Vec::new();
    let mut whole_workspace = false;
    let mut include_dev = false;
    let own = args.split(|arg| arg == "--").next().unwrap_or_default();
    for (word, value) in cargo_words(own) {
        match word {
            "--manifest-path" => manifest = Some(value?),
            "-C" => cwd = cwd.join(value?),
            "--config" => config_overrides.push(value?),
            "--target" => target_specs.extend(value.filter(|value| value.ends_with(".json"))),
            "-p" | "--package" => packages.push(value?),
            "--workspace" | "--all" => whole_workspace = true,
            "test" | "t" | "nextest" | "bench" | "--example" | "--examples" | "--test" | "--tests" | "--bench" | "--benches"
            | "--all-targets" => include_dev = true,
            _ => {}
        }
    }
    let direct_manifest = cargo_manifest(&cwd, manifest)?;
    let mut reads = Manifests::default();
    let workspace = workspace_root(&cwd, Some(&direct_manifest), &mut |path| reads.read(path)).ok()?;
    let workspace_manifest = workspace.join("Cargo.toml");
    let workspace_doc = reads.read(&workspace_manifest).ok()?;
    let workspace_packages = WorkspaceManifest { root: &workspace, doc: &workspace_doc };
    let mut selected = Vec::new();
    let direct = reads.read(&direct_manifest).ok();
    let direct = direct.as_deref();
    let mut paths = PathBudget::default();
    for &package in &packages {
        let name = package.split('@').next()?;
        let selected_manifest = if direct.and_then(package_name) == Some(name) {
            direct_manifest.clone()
        } else if package_name(&workspace_doc) == Some(name) {
            workspace_manifest.clone()
        } else {
            let workspace_table = workspace_doc.get("workspace")?;
            let members = workspace_paths(workspace_table, "members")?;
            let exclusions = workspace_paths(workspace_table, "exclude")?;
            let excluded = |manifest: &Path| {
                workspace_excluded(&workspace, manifest, &members, &exclusions)
            };
            // Preserve the shortcut for named workspace path dependencies, but
            // do not mistake a renamed or excluded dependency for this package.
            let shortcut = (|| {
                let path = workspace_packages.dependencies()?.get(name)?.get("path")?.as_str()?;
                Some(workspace.join(path).join("Cargo.toml"))
            })();
            let mut found = None;
            if let Some(path) = shortcut
                && !excluded(&path)
            {
                paths.charge(&path)?;
                if reads.read(&path).ok().as_deref().and_then(package_name) == Some(name) {
                    found = Some(path);
                }
            }
            if found.is_none() {
                for &member in &members {
                    found = find_workspace_member(&workspace, member, &mut |path| paths.charge(path), &mut |manifest| {
                        !excluded(manifest)
                            && reads.read(manifest).ok().as_deref().and_then(package_name) == Some(name)
                    })?;
                    if found.is_some() { break; }
                }
            }
            found?
        };
        paths.charge(&selected_manifest)?;
        selected.push(selected_manifest);
    }
    let mut manifests = BTreeSet::from([workspace_manifest, workspace.join("Cargo.lock")]);
    for value in target_specs {
        let spec = cwd.join(value);
        paths.charge(&spec)?;
        manifests.insert(spec);
    }
    // A root manifest without a package, or with `default-members`, selects members of its workspace.
    whole_workspace |= packages.is_empty() && direct.is_some_and(|doc| {
        package_name(doc).is_none()
            || doc.get("workspace").is_some_and(|table| table.get("default-members").is_some())
    });
    let mut inputs = LaunchInputs::default();
    if whole_workspace {
        // Its folder holds the members. Only what they use from elsewhere is missing, and
        // the folder stands also when that cannot be found.
        let reached = workspace_members(workspace_packages, &mut paths).and_then(|members| {
            LocalPackages::reached_from(members, include_dev, workspace_packages, &mut reads, &mut paths)
        });
        if let Some((reached, root)) = reached.zip(resolved(&workspace).ok()) {
            inputs.packages.extend(reached.directories.into_iter().filter(|package| !package.starts_with(&root)));
        }
        inputs.directories.push(workspace.clone());
    } else {
        if packages.is_empty() { selected.push(direct_manifest); }
        let reached = LocalPackages::reached_from(selected, include_dev, workspace_packages, &mut reads, &mut paths)?;
        inputs.packages.extend(reached.directories);
    }
    let mut config_reads = ConfigReadBudget {
        inputs: Some(ConfigInputs::default()),
        ..Default::default()
    };
    // The configuration files that admission reads, whether or not they parse.
    let home = cargo_home(&cwd, environment);
    let mut walk = ConfigWalk::default();
    for directory in config_directories(&cwd, home.as_deref()) {
        let _ = read_discovered_config(&directory, &mut config_reads, &mut walk);
    }
    for value in config_overrides {
        let _ = read_config_override(value, &cwd, &mut config_reads, &mut walk);
    }
    let config_inputs = config_reads.inputs?;
    if config_inputs.exhausted { return None; }
    for config in config_inputs.paths {
        paths.charge(&config)?;
        manifests.insert(config);
    }
    for directory in cwd.ancestors() {
        for name in ["rust-toolchain", "rust-toolchain.toml"] {
            let toolchain = directory.join(name);
            paths.charge(&toolchain)?;
            manifests.insert(toolchain);
        }
    }
    inputs.files = manifests.into_iter().collect();
    Some(inputs)
}

/// Manifests of the root package and of every member that exists.
fn workspace_members(workspace: WorkspaceManifest<'_>, paths: &mut PathBudget) -> Option<Vec<PathBuf>> {
    let mut found = Vec::new();
    if package_name(workspace.doc).is_some() {
        found.push(workspace.root.join("Cargo.toml"));
    }
    let Some(table) = workspace.doc.get("workspace") else { return Some(found); };
    let members = workspace_paths(table, "members")?;
    let exclusions = workspace_paths(table, "exclude")?;
    for &member in &members {
        find_workspace_member(workspace.root, member, &mut |path| paths.charge(path), &mut |manifest| {
            if manifest.is_file() && !workspace_excluded(workspace.root, manifest, &members, &exclusions) {
                found.push(manifest.to_path_buf());
            }
            false
        })?;
    }
    Some(found)
}
