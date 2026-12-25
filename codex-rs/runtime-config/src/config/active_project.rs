//! Owns finding the working directory's project entry.

use codex_config::ConfigLayerStack;
use codex_config::config_toml::ConfigToml;
use codex_config::config_toml::ProjectConfig;
use codex_exec_server::ExecutorFileSystem;
use codex_git_utils::resolve_root_git_project_for_trust;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::normalize_for_native_workdir;

pub(super) async fn locate_active_project(
    fs: &dyn ExecutorFileSystem,
    cfg: &ConfigToml,
    config_layer_stack: &ConfigLayerStack,
    ignore_project_config: bool,
    cwd: Option<std::path::PathBuf>,
    additional_writable_roots: Vec<std::path::PathBuf>,
) -> Result<(AbsolutePathBuf, Vec<AbsolutePathBuf>, ProjectConfig), std::io::Error> {
    let resolved_cwd = AbsolutePathBuf::try_from(normalize_for_native_workdir({
    use std::env;

    match cwd {
        None => {
            tracing::info!(target: "codex_core::config", "cwd not set, using current dir");
            env::current_dir()?
        }
        Some(p) if p.is_absolute() => p,
        Some(p) => {
            // Resolve relative path against the current working directory.
            tracing::info!(target: "codex_core::config", "cwd is relative, resolving against current dir");
            let mut current = env::current_dir()?;
            current.push(p);
            current
        }
    }
            }))?;
    let requested_additional_writable_roots: Vec<AbsolutePathBuf> = additional_writable_roots
    .into_iter()
    .map(|path| AbsolutePathBuf::resolve_path_against_base(path, resolved_cwd.as_path()))
    .collect();
    let project_discovery = if ignore_project_config {
    None
            } else {
    config_layer_stack
        .project_discovery()
        .filter(|discovery| discovery.matches(&resolved_cwd, fs))
            };
    let repo_root = if ignore_project_config {
    None
            } else if let Some(discovery) = project_discovery {
    discovery.git_trust_root().cloned()
            } else {
    resolve_root_git_project_for_trust(fs, &resolved_cwd).await
            };
    let active_project = if let Some(lookup_keys) =
    project_discovery.and_then(|discovery| discovery.active_project_lookup_keys())
            {
    cfg.get_active_project_for_lookup_keys(lookup_keys)
        .unwrap_or(ProjectConfig { trust_level: None })
            } else {
    cfg.get_active_project(
        resolved_cwd.as_path(),
        repo_root.as_ref().map(AbsolutePathBuf::as_path),
    )
    .unwrap_or(ProjectConfig { trust_level: None })
            };
    Ok((resolved_cwd, requested_additional_writable_roots, active_project))
}
