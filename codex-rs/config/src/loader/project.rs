mod discovery;

use self::discovery::discovery_metadata;
use self::discovery::find_git_checkout_root;
use self::discovery::find_project_root;
use super::layer_io::validate_config_toml_strictly;
use super::resolve_relative_paths_in_config_toml;
use crate::CONFIG_TOML_FILE;
use crate::ConfigLayerSource;
use crate::config_toml::ProjectConfig;
use crate::config_toml::ProjectLookup;
use crate::config_toml::normalize_project_lookup_key;
use crate::config_toml::normalized_project_lookup_keys;
use crate::state::ConfigLayerEntry;
use codex_file_system::ExecutorFileSystem;
use codex_git_utils::resolve_root_git_project_for_trust_from_checkout;
use codex_protocol::config_types::TrustLevel;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use std::io;
use std::path::Path;
use toml::Value as TomlValue;

// Project-local config comes from repository contents, so it should not get to
// choose where a user's credentials are sent or which local commands are run.
// These settings are still supported from user, system, managed, and runtime
// config layers.
const PROJECT_LOCAL_CONFIG_DENYLIST: &[&str] = &["openai_base_url", "chatgpt_base_url", "otel"];

pub(super) struct ProjectTrustContext {
    pub(super) project_root: AbsolutePathBuf,
    /// Whether `project_root` came from a marker rather than falling back to `cwd`.
    pub(super) has_project_root_marker: bool,
    project_root_key: String,
    project_root_lookup_keys: Vec<String>,
    pub(super) checkout_root: Option<AbsolutePathBuf>,
    pub(super) repo_root: Option<AbsolutePathBuf>,
    repo_root_key: Option<String>,
    repo_root_lookup_keys: Option<Vec<String>>,
    projects_trust: ProjectLookup<'static, TrustLevel>,
    user_config_file: AbsolutePathBuf,
}

struct ProjectTrustDecision {
    trust_level: Option<TrustLevel>,
    trust_key: String,
}

impl ProjectTrustDecision {
    fn is_trusted(&self) -> bool {
        matches!(self.trust_level, Some(TrustLevel::Trusted))
    }
}

impl ProjectTrustContext {
    fn decision_for_lookup_keys(
        &self,
        lookup_keys: impl IntoIterator<Item = String>,
    ) -> Option<ProjectTrustDecision> {
        lookup_keys.into_iter().find_map(|lookup_key| {
            self.projects_trust
                .get(&lookup_key)
                .map(|(trust_key, trust_level)| ProjectTrustDecision {
                    trust_level: Some(*trust_level),
                    trust_key: trust_key.to_string(),
                })
        })
    }

    pub(super) fn active_project_lookup_keys_for_cwd(&self, cwd: &AbsolutePathBuf) -> Vec<String> {
        let mut lookup_keys = normalized_project_lookup_keys(cwd.as_path());
        if let Some(repo_root_lookup_keys) = self.repo_root_lookup_keys.as_ref() {
            for key in repo_root_lookup_keys {
                if !lookup_keys.contains(key) {
                    lookup_keys.push(key.clone());
                }
            }
        }
        lookup_keys
    }

    fn decision_for_dir(&self, dir: &AbsolutePathBuf) -> ProjectTrustDecision {
        if let Some(decision) =
            self.decision_for_lookup_keys(normalized_project_lookup_keys(dir.as_path()))
        {
            return decision;
        }

        if let Some(decision) = self.decision_for_lookup_keys(self.project_root_lookup_keys.clone())
        {
            return decision;
        }

        if let Some(repo_root_lookup_keys) = self.repo_root_lookup_keys.clone()
            && let Some(decision) = self.decision_for_lookup_keys(repo_root_lookup_keys)
        {
            return decision;
        }

        ProjectTrustDecision {
            trust_level: None,
            trust_key: self
                .repo_root_key
                .clone()
                .unwrap_or_else(|| self.project_root_key.clone()),
        }
    }

    fn disabled_reason_for_decision(&self, decision: &ProjectTrustDecision) -> Option<String> {
        if decision.is_trusted() {
            return None;
        }

        let gated_features = "project-local config, hooks, and exec policies";
        let trust_key = decision.trust_key.as_str();
        let user_config_file = self.user_config_file.as_path().display();
        match decision.trust_level {
            Some(TrustLevel::Untrusted) => Some(format!(
                "{trust_key} is marked as untrusted in {user_config_file}. To load {gated_features}, mark it trusted."
            )),
            _ => Some(format!(
                "To load {gated_features}, add {trust_key} as a trusted project in {user_config_file}."
            )),
        }
    }

    fn root_checkout_hooks_folder_for_dir(&self, dir: &AbsolutePathBuf) -> Option<AbsolutePathBuf> {
        let checkout_root = self.checkout_root.as_ref()?;
        let repo_root = self.repo_root.as_ref()?;
        // Regular checkouts resolve both paths to the same root; linked worktrees do not.
        if checkout_root == repo_root {
            return None;
        }

        let relative_dir = dir.as_path().strip_prefix(checkout_root.as_path()).ok()?;
        Some(repo_root.join(relative_dir).join(".codex"))
    }
}

fn project_layer_entry(
    dot_codex_folder: &AbsolutePathBuf,
    config: TomlValue,
    disabled_reason: Option<String>,
    hooks_config_folder_override: Option<AbsolutePathBuf>,
) -> ConfigLayerEntry {
    let source = ConfigLayerSource::Project {
        dot_codex_folder: dot_codex_folder.clone(),
    };

    let entry = if let Some(reason) = disabled_reason {
        ConfigLayerEntry::new_disabled(source, config, reason)
    } else {
        ConfigLayerEntry::new(source, config)
    };
    entry.with_hooks_config_folder_override(hooks_config_folder_override)
}

fn sanitize_project_config(config: &mut TomlValue) -> Vec<String> {
    let Some(table) = config.as_table_mut() else {
        return Vec::new();
    };

    let mut ignored_keys = Vec::new();
    for key in PROJECT_LOCAL_CONFIG_DENYLIST {
        if table.remove(*key).is_some() {
            ignored_keys.push((*key).to_string());
        }
    }
    // Lock replay replaces ordinary layers with authoritative user contents.
    // Repository provenance must never select that replacement (or its output).
    if let Some(debug) = table.get_mut("debug").and_then(TomlValue::as_table_mut)
        && debug.remove("config_lockfile").is_some()
    {
        ignored_keys.push("debug.config_lockfile".to_string());
    }

    ignored_keys
}

fn project_ignored_config_keys_warning(
    dot_codex_folder: &AbsolutePathBuf,
    ignored_keys: &[String],
) -> String {
    let config_path = dot_codex_folder.join(CONFIG_TOML_FILE);
    let ignored_keys = ignored_keys.join(", ");
    format!(
        concat!(
            "Ignored unsupported project-local config keys in {config_path}: {ignored_keys}. ",
            "If you want these settings to apply, manually set them in your ",
            "user-level config.toml."
        ),
        config_path = config_path.display(),
        ignored_keys = ignored_keys,
    )
}

pub(super) async fn project_trust_context(
    fs: &dyn ExecutorFileSystem,
    projects: std::collections::HashMap<String, ProjectConfig>,
    cwd: &AbsolutePathBuf,
    project_root_markers: &[String],
    user_config_file: &AbsolutePathBuf,
) -> io::Result<ProjectTrustContext> {
    let mut probes = std::collections::HashMap::new();
    let discovered_root = find_project_root(fs, cwd, project_root_markers, &mut probes).await?;
    let has_project_root_marker = discovered_root.is_some();
    let project_root = discovered_root.unwrap_or_else(|| cwd.clone());

    let project_root_lookup_keys = normalized_project_lookup_keys(project_root.as_path());
    let project_root_key = project_root_lookup_keys
        .first()
        .cloned()
        .unwrap_or_else(|| project_trust_key(project_root.as_path()));
    let checkout_root = find_git_checkout_root(fs, cwd, &mut probes).await?;
    let repo_root = match checkout_root.as_ref() {
        Some(root) => resolve_root_git_project_for_trust_from_checkout(fs, root).await,
        None => None,
    };
    let repo_root_lookup_keys = repo_root
        .as_ref()
        .map(|root| normalized_project_lookup_keys(root.as_path()));
    let repo_root_key = repo_root_lookup_keys
        .as_ref()
        .and_then(|keys| keys.first().cloned());

    let projects_trust = ProjectLookup::new(
        projects
            .into_iter()
            .filter_map(|(key, project)| project.trust_level.map(|trust_level| (key, trust_level)))
            .collect(),
    );

    Ok(ProjectTrustContext {
        project_root,
        has_project_root_marker,
        project_root_key,
        project_root_lookup_keys,
        checkout_root,
        repo_root,
        repo_root_key,
        repo_root_lookup_keys,
        projects_trust,
        user_config_file: user_config_file.clone(),
    })
}

/// Canonicalize the path and convert it to a string to be used as a key in the
/// projects trust map. On Windows, strips UNC, when possible, to try to ensure
/// that different paths that point to the same location have the same key.
pub fn project_trust_key(path: &Path) -> String {
    normalized_project_lookup_keys(path)
        .into_iter()
        .next()
        .unwrap_or_else(|| normalize_project_lookup_key(&path.to_string_lossy()))
}

// Discovery needs only these top-level values; full layers are retained for the final config.
pub(super) fn merge_project_discovery_layer(base: &mut TomlValue, layer: &TomlValue) {
    let discovery = match layer {
        TomlValue::Table(table) => TomlValue::Table(
            ["project_root_markers", "projects"]
                .into_iter()
                .filter_map(|key| table.get(key).map(|value| (key.to_owned(), value.clone())))
                .collect(),
        ),
        value => value.clone(),
    };
    crate::merge::merge_owned_toml_values(base, discovery);
}

pub(super) struct LoadedProjectLayers {
    pub(super) layers: Vec<ConfigLayerEntry>,
    pub(super) startup_warnings: Vec<String>,
}

/// Return the appropriate list of layers (each with
/// [ConfigLayerSource::Project] as the source) between `cwd` and
/// `project_root`, inclusive. The list is ordered in _increasing_ precdence,
/// starting from folders closest to `project_root` (which is the lowest
/// precedence) to those closest to `cwd` (which is the highest precedence).
/// Any warnings are stack-level startup messages, not additional config layers.
pub(super) async fn load_project_layers(
    fs: &dyn ExecutorFileSystem,
    cwd: &AbsolutePathBuf,
    project_root: &AbsolutePathBuf,
    trust_context: &ProjectTrustContext,
    codex_home: &Path,
    strict_config: bool,
) -> io::Result<LoadedProjectLayers> {
    use futures::StreamExt;

    let codex_home_abs = AbsolutePathBuf::from_absolute_path(codex_home)?;
    let codex_home_normalized = fs
        .canonicalize(&PathUri::from_abs_path(&codex_home_abs), None)
        .await
        .unwrap_or_else(|_| PathUri::from_abs_path(&codex_home_abs));
    let mut dirs = cwd
        .ancestors()
        .scan(false, |done, a| {
            if *done {
                None
            } else {
                if &a == project_root {
                    *done = true;
                }
                Some(a)
            }
        })
        .collect::<Vec<_>>();
    dirs.reverse();

    // Each directory's layer depends only on its own trust decision and its own
    // files, so read-only acquisition overlaps across directories. Outcomes are
    // taken root-to-cwd, which keeps layer precedence, warning order and the
    // first reported error exactly as in a one-directory-at-a-time walk.
    let mut dirs = dirs.into_iter();
    let mut in_flight = futures::stream::FuturesOrdered::new();
    let mut layers = Vec::new();
    let mut startup_warnings = Vec::new();
    loop {
        while in_flight.len() < MAX_CONCURRENT_PROJECT_LAYER_LOADS {
            let Some(dir) = dirs.next() else {
                break;
            };
            in_flight.push_back(load_project_layer(
                fs,
                dir,
                trust_context,
                &codex_home_abs,
                &codex_home_normalized,
                strict_config,
            ));
        }
        let Some(outcome) = in_flight.next().await else {
            break;
        };
        if let Some((layer, startup_warning)) = outcome? {
            layers.push(layer);
            startup_warnings.extend(startup_warning);
        }
    }

    Ok(LoadedProjectLayers {
        layers,
        startup_warnings,
    })
}

// Directories between the project root and cwd acquired at once. Unmeasured;
// each slot is a few metadata requests and at most two small file reads.
const MAX_CONCURRENT_PROJECT_LAYER_LOADS: usize = 4;

/// Loads the project layer of one directory: `None` when it contributes no
/// layer, otherwise the layer and its startup warning, if any.
async fn load_project_layer(
    fs: &dyn ExecutorFileSystem,
    dir: AbsolutePathBuf,
    trust_context: &ProjectTrustContext,
    codex_home_abs: &AbsolutePathBuf,
    codex_home_normalized: &PathUri,
    strict_config: bool,
) -> io::Result<Option<(ConfigLayerEntry, Option<String>)>> {
    let decision = trust_context.decision_for_dir(&dir);
    let disabled_reason = trust_context.disabled_reason_for_decision(&decision);
    let dot_codex_abs = dir.join(".codex");
    let hooks_config_folder_override = trust_context.root_checkout_hooks_folder_for_dir(&dir);
    let dot_codex_uri = PathUri::from_abs_path(&dot_codex_abs);
    let (local_exists, local_missing) = match fs.get_metadata(&dot_codex_uri, None).await {
        Ok(metadata) => (metadata.is_directory, false),
        Err(err) if err.kind() == io::ErrorKind::NotFound => (false, true),
        Err(err) if err.kind() == io::ErrorKind::NotADirectory => (false, false),
        // Keep a disabled placeholder for an inaccessible project, but
        // do not let irrelevant filesystem errors reject trusted layers.
        Err(_) if disabled_reason.is_some() => (true, false),
        Err(err) => {
            return Err(io::Error::new(
                err.kind(),
                format!("Failed to inspect {}: {err}", dot_codex_abs.display()),
            ));
        }
    };
    let hooks_exist = if !local_exists {
        if let Some(folder) = &hooks_config_folder_override {
            match discovery_metadata(fs, folder).await {
                Ok(metadata) => metadata.is_some_and(|metadata| metadata.is_directory),
                Err(_) if disabled_reason.is_some() => true,
                Err(error) => return Err(error),
            }
        } else {
            false
        }
    } else {
        false
    };
    if !local_exists && !hooks_exist {
        return Ok(None);
    }

    // A missing worktree-local directory cannot alias CODEX_HOME or
    // contain config.toml. Keep probing present or non-directory paths
    // so symlink and read-error behavior is unchanged for those cases.
    let dot_codex_normalized = if local_missing {
        dot_codex_uri
    } else {
        fs.canonicalize(&dot_codex_uri, None)
            .await
            .unwrap_or(dot_codex_uri)
    };
    if dot_codex_abs == *codex_home_abs || dot_codex_normalized == *codex_home_normalized {
        return Ok(None);
    }
    if disabled_reason.is_some() {
        return Ok(Some((
            project_layer_entry(
                &dot_codex_abs,
                TomlValue::Table(toml::map::Map::new()),
                disabled_reason,
                hooks_config_folder_override,
            ),
            None,
        )));
    }
    let config_file = dot_codex_abs.join(CONFIG_TOML_FILE);
    let contents = if local_missing {
        None
    } else {
        let config_file_uri = PathUri::from_abs_path(&config_file);
        match fs.read_file_text(&config_file_uri, /*sandbox*/ None).await {
            Ok(contents) => Some(contents),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => {
                let config_file_display = config_file.as_path().display();
                return Err(io::Error::new(
                    err.kind(),
                    format!("Failed to read project config file {config_file_display}: {err}"),
                ));
            }
        }
    };
    match contents {
        Some(contents) => {
            let config: TomlValue = match toml::from_str(&contents) {
                Ok(config) => config,
                Err(e) => {
                    if decision.is_trusted() {
                        let config_file_display = config_file.as_path().display();
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "Error parsing project config file {config_file_display}: {e}"
                            ),
                        ));
                    }
                    return Ok(Some((
                        project_layer_entry(
                            &dot_codex_abs,
                            TomlValue::Table(toml::map::Map::new()),
                            disabled_reason.clone(),
                            hooks_config_folder_override.clone(),
                        ),
                        None,
                    )));
                }
            };
            let mut config = config;
            let ignored_project_config_keys = sanitize_project_config(&mut config);
            // Linked worktrees never use their local hooks. The effective
            // root-checkout subtree is validated against its own source.
            if decision.is_trusted() && hooks_config_folder_override.is_some()
                && let Some(table) = config.as_table_mut()
            {
                table.remove("hooks");
            }
            if disabled_reason.is_none() && strict_config {
                validate_config_toml_strictly(
                    config_file.as_path(),
                    &contents,
                    &config,
                    dot_codex_abs.as_path(),
                )?;
            }
            let config =
                resolve_relative_paths_in_config_toml(config, dot_codex_abs.as_path())?;
            let config = merge_root_checkout_project_hooks(
                fs,
                config,
                hooks_config_folder_override.as_ref(),
                decision.is_trusted(),
                strict_config,
            )
            .await?;
            let startup_warning = (disabled_reason.is_none()
                && !ignored_project_config_keys.is_empty())
            .then(|| {
                project_ignored_config_keys_warning(&dot_codex_abs, &ignored_project_config_keys)
            });
            let entry = project_layer_entry(
                &dot_codex_abs,
                config,
                disabled_reason.clone(),
                hooks_config_folder_override.clone(),
            );
            Ok(Some((
                entry.with_raw_toml(contents, dot_codex_abs.clone()),
                startup_warning,
            )))
        }
        None => {
            // With no config.toml, keep the project layer for inherited
            // hooks and any subfolders significant to the ConfigLayerStack.
            let config = merge_root_checkout_project_hooks(
                fs,
                TomlValue::Table(toml::map::Map::new()),
                hooks_config_folder_override.as_ref(),
                decision.is_trusted(),
                strict_config,
            )
            .await?;
            Ok(Some((
                project_layer_entry(
                    &dot_codex_abs,
                    config,
                    disabled_reason,
                    hooks_config_folder_override,
                ),
                None,
            )))
        }
    }
}

/// For linked worktrees, preserve ordinary worktree-local project config while
/// replacing only hook declarations with the matching root-checkout layer.
async fn merge_root_checkout_project_hooks(
    fs: &dyn ExecutorFileSystem,
    mut config: TomlValue,
    hooks_config_folder_override: Option<&AbsolutePathBuf>,
    is_trusted: bool,
    strict_config: bool,
) -> io::Result<TomlValue> {
    if !is_trusted {
        return Ok(config);
    }
    let Some(hooks_config_folder) = hooks_config_folder_override else {
        return Ok(config);
    };
    let hooks_config_file = hooks_config_folder.join(CONFIG_TOML_FILE);
    let hooks_config_file_uri = PathUri::from_abs_path(&hooks_config_file);
    let root_hooks = match fs
        .read_file_text(&hooks_config_file_uri, /*sandbox*/ None)
        .await
    {
        Ok(contents) => {
            let mut parsed: TomlValue = toml::from_str(&contents).map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "Error parsing project hooks config file {}: {err}",
                        hooks_config_file.as_path().display()
                    ),
                )
            })?;
            if let Some(hooks) = parsed.as_table_mut().and_then(|table| table.remove("hooks")) {
                // Only hooks are imported. Check the original value before path
                // resolution, and use the root-checkout file for diagnostics.
                let hooks = TomlValue::Table(toml::map::Map::from_iter([("hooks".into(), hooks)]));
                if strict_config {
                    validate_config_toml_strictly(
                        hooks_config_file.as_path(),
                        &contents,
                        &hooks,
                        hooks_config_folder.as_path(),
                    )?;
                }
                let mut resolved =
                    resolve_relative_paths_in_config_toml(hooks, hooks_config_folder.as_path())?;
                resolved.as_table_mut().and_then(|table| table.remove("hooks"))
            } else {
                None
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(io::Error::new(
                err.kind(),
                format!(
                    "Failed to read project hooks config file {}: {err}",
                    hooks_config_file.as_path().display()
                ),
            ));
        }
    };

    let Some(config_table) = config.as_table_mut() else {
        return Ok(config);
    };
    config_table.remove("hooks");
    if let Some(hooks) = root_hooks {
        config_table.insert("hooks".to_string(), hooks);
    }
    Ok(config)
}
