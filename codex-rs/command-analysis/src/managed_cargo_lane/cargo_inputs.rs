//! Owns which local packages and configuration files a Cargo command reads.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::path::Path;

use codex_shell_command::launch::cargo_words;

use super::configuration::CONFIG_MAX_BYTES;
use super::configuration::CONFIG_MAX_FILES;
use super::configuration::ConfigInputs;
use super::configuration::ConfigReadBudget;
use super::configuration::ConfigWalk;
use super::configuration::cargo_home;
use super::configuration::cargo_manifest;
use super::configuration::config_directories;
use super::configuration::read_config_override;
use super::configuration::read_discovered_config;
use super::configuration::read_toml_with_limits;
use super::configuration::resolved;
use super::configuration::workspace_excluded;
use super::configuration::workspace_paths;
use super::configuration::workspace_root;
use super::package_graph::GRAPH_MAX_BYTES;
use super::package_graph::GRAPH_MAX_FILES;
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
            "test" | "bench" | "--example" | "--examples" | "--test" | "--tests" | "--bench" | "--benches"
            | "--all-targets" => include_dev = true,
            _ => {}
        }
    }
    let direct_manifest = cargo_manifest(&cwd, manifest)?;
    let mut workspace_reads = ConfigReadBudget::default();
    let workspace = workspace_root(&cwd, Some(&direct_manifest), &mut |path| {
        read_toml_with_limits(path, &mut workspace_reads, CONFIG_MAX_FILES, CONFIG_MAX_BYTES)
    }).ok()?;
    let workspace_manifest = workspace.join("Cargo.toml");
    let mut graph_reads = ConfigReadBudget::default();
    let mut read_manifest = |path: &Path| {
        read_toml_with_limits(path, &mut graph_reads, GRAPH_MAX_FILES, GRAPH_MAX_BYTES).ok()
    };
    let workspace_doc = read_manifest(&workspace_manifest)?;
    let workspace_packages = WorkspaceManifest { root: &workspace, doc: &workspace_doc };
    let mut pending = VecDeque::new();
    let direct_doc = (direct_manifest != workspace_manifest)
        .then(|| read_manifest(&direct_manifest))
        .flatten();
    let direct = if direct_manifest == workspace_manifest { Some(&workspace_doc) } else { direct_doc.as_ref() };
    let mut paths = PathBudget::default();
    let mut charge = |path: &Path| paths.charge(path);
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
                charge(&path)?;
                if read_manifest(&path).as_ref().and_then(package_name) == Some(name) {
                    found = Some(path);
                }
            }
            if found.is_none() {
                for &member in &members {
                    found = find_workspace_member(&workspace, member, &mut charge, &mut |manifest| {
                        !excluded(manifest)
                            && read_manifest(manifest).as_ref().and_then(package_name) == Some(name)
                    })?;
                    if found.is_some() { break; }
                }
            }
            found?
        };
        charge(&selected_manifest)?;
        pending.push_back((selected_manifest, true));
    }
    if packages.is_empty() { pending.push_back((direct_manifest, true)); }
    let mut manifests = BTreeSet::from([workspace_manifest, workspace.join("Cargo.lock")]);
    for value in target_specs {
        let spec = cwd.join(value);
        charge(&spec)?;
        manifests.insert(spec);
    }
    // A root manifest without a package selects the members of its workspace.
    whole_workspace |= packages.is_empty() && direct.is_some_and(|doc| package_name(doc).is_none());
    if whole_workspace {
        pending.clear();
    }
    let mut inputs = LaunchInputs::default();
    let mut seen = BTreeSet::new();
    while let Some((manifest, selected)) = pending.pop_front() {
        let manifest = resolved(&manifest).ok()?;
        if !seen.insert(manifest.clone()) { continue; }
        let doc = read_manifest(&manifest)?;
        let directory = manifest.parent()?;
        inputs.packages.push(directory.to_path_buf());
        for dependency in workspace_packages.local_dependencies(&doc, directory, selected && include_dev)? {
            let path = dependency.join("Cargo.toml");
            charge(&path)?;
            pending.push_back((path, false));
        }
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
        charge(&config)?;
        manifests.insert(config);
    }
    for directory in cwd.ancestors() {
        for name in ["rust-toolchain", "rust-toolchain.toml"] {
            let toolchain = directory.join(name);
            charge(&toolchain)?;
            manifests.insert(toolchain);
        }
    }
    if whole_workspace {
        inputs.directories.push(workspace);
    }
    inputs.files = manifests.into_iter().collect();
    Some(inputs)
}
