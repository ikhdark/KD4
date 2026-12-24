use crate::config_requirements::ConfigRequirements;
use crate::config_requirements::ConfigRequirementsToml;

use super::fingerprint::record_origins;
use super::fingerprint::version_for_toml;
use super::merge::merge_toml_values;
use crate::CloudConfigBundleLoader;
use crate::ConfigLayer;
use crate::ConfigLayerMetadata;
use crate::ConfigLayerSource;
use crate::ProfileV2Name;
use codex_file_system::ExecutorFileSystem;
use codex_file_system::FileSystemDiscoveryIdentity;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use toml::Value as TomlValue;

/// User-facing config loading behavior that is not part of the config document.
#[derive(Debug, Default, Clone)]
pub struct ConfigLoadOptions {
    pub loader_overrides: LoaderOverrides,
    pub strict_config: bool,
    pub cloud_config_bundle: CloudConfigBundleLoader,
}

impl From<LoaderOverrides> for ConfigLoadOptions {
    fn from(loader_overrides: LoaderOverrides) -> Self {
        Self {
            loader_overrides,
            strict_config: false,
            cloud_config_bundle: CloudConfigBundleLoader::default(),
        }
    }
}

/// LoaderOverrides overrides managed configuration inputs.
#[derive(Debug, Default, Clone)]
pub struct LoaderOverrides {
    pub user_config_path: Option<AbsolutePathBuf>,
    pub user_config_profile: Option<ProfileV2Name>,
    pub managed_config_path: Option<PathBuf>,
    pub system_config_path: Option<PathBuf>,
    pub system_requirements_path: Option<PathBuf>,
    pub ignore_managed_requirements: bool,
    pub ignore_user_config: bool,
    pub ignore_user_and_project_exec_policy_rules: bool,
}

impl LoaderOverrides {
    pub fn user_config_path(&self, codex_home: &Path) -> std::io::Result<AbsolutePathBuf> {
        match self.user_config_path.as_ref() {
            Some(path) => Ok(path.clone()),
            None => Ok(AbsolutePathBuf::resolve_path_against_base(
                crate::CONFIG_TOML_FILE,
                codex_home,
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConfigLayerEntry {
    pub name: ConfigLayerSource,
    pub config: TomlValue,
    pub version: String,
    pub disabled_reason: Option<String>,
    raw_toml: Option<RawTomlLayer>,
    hooks_config_folder_override: Option<AbsolutePathBuf>,
    session_flag_overlay: Option<SessionFlagOverlay>,
}

// Preserve the common SessionFlags precedence and wire identity. Only the
// startup diagnostic needs to distinguish overrides from thread config.
#[derive(Debug, Clone, PartialEq)]
enum SessionFlagOverlay {
    ThreadConfig,
    Request(Vec<Vec<String>>),
}

#[derive(Debug, Clone, PartialEq)]
struct RawTomlLayer {
    contents: std::sync::Arc<str>,
    base_dir: AbsolutePathBuf,
}

impl ConfigLayerEntry {
    pub fn new(name: ConfigLayerSource, config: TomlValue) -> Self {
        let version = version_for_toml(&config);
        Self {
            name,
            config,
            version,
            disabled_reason: None,
            raw_toml: None,
            hooks_config_folder_override: None,
            session_flag_overlay: None,
        }
    }

    pub(crate) fn thread_session(config: TomlValue) -> Self {
        let mut entry = Self::new(ConfigLayerSource::SessionFlags, config);
        entry.session_flag_overlay = Some(SessionFlagOverlay::ThreadConfig);
        entry
    }

    pub fn new_with_raw_toml(
        name: ConfigLayerSource,
        config: TomlValue,
        raw_toml: impl Into<std::sync::Arc<str>>,
        raw_toml_base_dir: AbsolutePathBuf,
    ) -> Self {
        Self::new(name, config).with_raw_toml(raw_toml, raw_toml_base_dir)
    }

    pub fn new_disabled(
        name: ConfigLayerSource,
        config: TomlValue,
        disabled_reason: impl Into<String>,
    ) -> Self {
        let mut entry = Self::new(name, config);
        entry.disabled_reason = Some(disabled_reason.into());
        entry
    }

    pub fn is_disabled(&self) -> bool {
        self.disabled_reason.is_some()
    }

    pub(crate) fn with_raw_toml(
        mut self,
        contents: impl Into<std::sync::Arc<str>>,
        base_dir: AbsolutePathBuf,
    ) -> Self {
        self.raw_toml = Some(RawTomlLayer {
            contents: contents.into(),
            base_dir,
        });
        self
    }

    pub fn raw_toml(&self) -> Option<&str> {
        self.raw_toml_source().map(AsRef::as_ref)
    }

    pub(crate) fn raw_toml_source(&self) -> Option<&std::sync::Arc<str>> {
        self.raw_toml.as_ref().map(|raw_toml| &raw_toml.contents)
    }

    pub fn raw_toml_base_dir(&self) -> Option<&AbsolutePathBuf> {
        self.raw_toml.as_ref().map(|raw_toml| &raw_toml.base_dir)
    }

    pub(crate) fn with_hooks_config_folder_override(
        mut self,
        hooks_config_folder_override: Option<AbsolutePathBuf>,
    ) -> Self {
        self.hooks_config_folder_override = hooks_config_folder_override;
        self
    }

    pub fn metadata(&self) -> ConfigLayerMetadata {
        ConfigLayerMetadata {
            name: self.name.clone(),
            version: self.version.clone(),
        }
    }

    pub fn as_layer(&self) -> ConfigLayer {
        ConfigLayer {
            name: self.name.clone(),
            version: self.version.clone(),
            config: serde_json::to_value(&self.config).unwrap_or(JsonValue::Null),
            disabled_reason: self.disabled_reason.clone(),
        }
    }

    // Get the `.codex/` folder associated with this config layer, if any.
    pub fn config_folder(&self) -> Option<AbsolutePathBuf> {
        match &self.name {
            ConfigLayerSource::System { file } => file.parent(),
            ConfigLayerSource::CloudBaseline { .. }
            | ConfigLayerSource::EnterpriseManaged { .. }
            | ConfigLayerSource::CloudSystemOverlay { .. } => None,
            ConfigLayerSource::User { file, .. } => file.parent(),
            ConfigLayerSource::Project { dot_codex_folder } => Some(dot_codex_folder.clone()),
            ConfigLayerSource::SessionFlags => None,
            ConfigLayerSource::LegacyManagedConfigTomlFromFile { .. } => None,
        }
    }

    /// Returns the `.codex/` folder that should be used for hook declarations.
    ///
    /// Project layers normally use their own config folder. Linked Git worktrees
    /// can instead point hook discovery at the matching folder from the root
    /// checkout while the rest of the project config still comes from the
    /// worktree.
    pub fn hooks_config_folder(&self) -> Option<AbsolutePathBuf> {
        self.hooks_config_folder_override
            .clone()
            .or_else(|| self.config_folder())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigLayerStackOrdering {
    LowestPrecedenceFirst,
    HighestPrecedenceFirst,
}

/// Project-boundary evidence captured while loading a configuration snapshot.
///
/// The filesystem identity keeps this process-local evidence from being reused
/// against a different executor filesystem that happens to expose the same
/// path strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectDiscoveryContext {
    cwd: AbsolutePathBuf,
    project_root: AbsolutePathBuf,
    project_root_markers: Vec<String>,
    git_checkout_root: Option<AbsolutePathBuf>,
    git_trust_root: Option<AbsolutePathBuf>,
    active_project_lookup_keys: Option<Vec<String>>,
    /// Whether an ancestor of `cwd` held one of `project_root_markers`. When the
    /// loader did not record it, assume one was found (the conservative answer).
    has_project_root_marker: bool,
    filesystem_identity: Option<FileSystemDiscoveryIdentity>,
}

impl ProjectDiscoveryContext {
    pub fn new(
        cwd: AbsolutePathBuf,
        project_root: AbsolutePathBuf,
        project_root_markers: Vec<String>,
        git_checkout_root: Option<AbsolutePathBuf>,
        git_trust_root: Option<AbsolutePathBuf>,
        fs: &dyn ExecutorFileSystem,
    ) -> Self {
        Self {
            cwd,
            project_root,
            project_root_markers,
            git_checkout_root,
            git_trust_root,
            active_project_lookup_keys: None,
            has_project_root_marker: true,
            filesystem_identity: fs.discovery_identity(),
        }
    }

    pub fn with_active_project_lookup_keys(mut self, lookup_keys: Vec<String>) -> Self {
        self.active_project_lookup_keys = Some(lookup_keys);
        self
    }

    pub fn with_project_root_marker(mut self, has_project_root_marker: bool) -> Self {
        self.has_project_root_marker = has_project_root_marker;
        self
    }

    pub fn has_project_root_marker(&self) -> bool {
        self.has_project_root_marker
    }

    pub fn matches(&self, cwd: &AbsolutePathBuf, fs: &dyn ExecutorFileSystem) -> bool {
        self.matches_cwd(cwd)
            && self
                .filesystem_identity
                .as_ref()
                .is_some_and(|identity| fs.discovery_identity().as_ref() == Some(identity))
    }

    pub fn matches_cwd(&self, cwd: &AbsolutePathBuf) -> bool {
        self.cwd == *cwd
    }

    pub fn cwd(&self) -> &AbsolutePathBuf {
        &self.cwd
    }

    pub fn project_root(&self) -> &AbsolutePathBuf {
        &self.project_root
    }

    pub fn project_root_markers(&self) -> &[String] {
        &self.project_root_markers
    }

    pub fn git_checkout_root(&self) -> Option<&AbsolutePathBuf> {
        self.git_checkout_root.as_ref()
    }

    pub fn git_trust_root(&self) -> Option<&AbsolutePathBuf> {
        self.git_trust_root.as_ref()
    }

    pub fn active_project_lookup_keys(&self) -> Option<&[String]> {
        self.active_project_lookup_keys.as_deref()
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ConfigLayerStack {
    /// Layers are listed from lowest precedence (base) to highest (top), so
    /// later entries in the Vec override earlier ones.
    layers: Vec<ConfigLayerEntry>,

    /// Index into [layers] of the active user config layer, if any.
    ///
    /// When profile config is active, there can be more than one user layer:
    /// the base `$CODEX_HOME/config.toml` layer followed by the profile override
    /// layer. This index points at the highest-precedence user layer because that
    /// is the writable layer for profile-aware edits.
    user_layer_index: Option<usize>,

    /// Constraints that must be enforced when deriving a [Config] from the
    /// layers.
    requirements: ConfigRequirements,

    /// Raw requirements data as loaded from requirements.toml and legacy
    /// sources. This preserves the original allow-lists so they can be
    /// surfaced via APIs.
    requirements_toml: ConfigRequirementsToml,

    /// Whether execpolicy should skip `.rules` files from user and project config-layer folders.
    ignore_user_and_project_exec_policy_rules: bool,

    /// Startup warnings discovered while building this stack.
    ///
    /// `None` means the loader did not check for stack-level warnings, while
    /// `Some(vec![])` means it checked and found nothing to report.
    startup_warnings: Option<Vec<String>>,

    /// Discovery results that were used to construct this exact layer stack.
    project_discovery: Option<ProjectDiscoveryContext>,
}

impl ConfigLayerStack {
    pub fn new(
        layers: Vec<ConfigLayerEntry>,
        requirements: ConfigRequirements,
        requirements_toml: ConfigRequirementsToml,
    ) -> std::io::Result<Self> {
        let user_layer_index = verify_layer_ordering(&layers)?;
        Ok(Self {
            layers,
            user_layer_index,
            requirements,
            requirements_toml,
            ignore_user_and_project_exec_policy_rules: false,
            startup_warnings: None,
            project_discovery: None,
        })
    }

    pub fn with_project_discovery(mut self, discovery: ProjectDiscoveryContext) -> Self {
        self.project_discovery = Some(discovery);
        self
    }

    /// Resolve the boundary before project-local layers can influence it.
    pub fn non_project_root_markers(&self) -> std::io::Result<Vec<String>> {
        let mut merged = TomlValue::Table(toml::map::Map::new());
        for layer in &self.layers {
            if !layer.is_disabled() && !matches!(layer.name, ConfigLayerSource::Project { .. }) {
                merge_toml_values(&mut merged, &layer.config);
            }
        }
        Ok(crate::project_root_markers_from_config(&merged)?
            .unwrap_or_else(crate::default_project_root_markers))
    }

    pub fn with_project_discovery_from(mut self, other: &Self) -> Self {
        self.project_discovery = other
            .project_discovery
            .as_ref()
            .filter(|discovery| {
                // The loader includes the legacy managed file when choosing
                // the boundary, before it adds project-local layers.
                let markers = self
                    .layers
                    .iter()
                    .rev()
                    .filter(|layer| {
                        !layer.is_disabled()
                            && !matches!(layer.name, ConfigLayerSource::Project { .. })
                    })
                    .find(|layer| layer.config.get("project_root_markers").is_some())
                    .map(|layer| {
                        crate::project_root_markers::project_root_markers_from_config(&layer.config)
                    })
                    .transpose();
                match markers {
                    Ok(markers) => {
                        markers.flatten().unwrap_or_else(
                            crate::project_root_markers::default_project_root_markers,
                        ) == discovery.project_root_markers
                    }
                    Err(_) => false,
                }
            })
            .cloned();
        self
    }

    pub fn project_discovery(&self) -> Option<&ProjectDiscoveryContext> {
        self.project_discovery.as_ref()
    }

    /// Whether discovery found no project root marker, no git checkout and no
    /// project-local `.codex` layer for the cwd. Returns false when project
    /// discovery was skipped. Mirrors upstream's `is_projectless`: a directory
    /// outside any project must not have trust persisted for it, since that
    /// would pre-approve project config created there later.
    pub fn is_projectless(&self) -> bool {
        self.project_discovery.as_ref().is_some_and(|discovery| {
            !discovery.has_project_root_marker()
                && discovery.git_checkout_root().is_none()
                && !self
                    .layers
                    .iter()
                    .any(|layer| matches!(layer.name, ConfigLayerSource::Project { .. }))
        })
    }

    pub fn with_user_and_project_exec_policy_rules_ignored(
        mut self,
        ignore_user_and_project_exec_policy_rules: bool,
    ) -> Self {
        self.ignore_user_and_project_exec_policy_rules = ignore_user_and_project_exec_policy_rules;
        self
    }

    pub fn ignore_user_and_project_exec_policy_rules(&self) -> bool {
        self.ignore_user_and_project_exec_policy_rules
    }

    pub(crate) fn with_startup_warnings(mut self, startup_warnings: Vec<String>) -> Self {
        self.startup_warnings = Some(startup_warnings);
        self
    }

    pub fn startup_warnings(&self) -> Option<&[String]> {
        self.startup_warnings.as_deref()
    }

    /// Returns the active raw user config layer, if any.
    ///
    /// This does not merge other config layers or apply any requirements. When
    /// a profile-v2 layer is active, this returns that profile layer rather than
    /// the base `$CODEX_HOME/config.toml` layer because the active layer is the
    /// writable target for profile-aware edits.
    pub fn get_active_user_layer(&self) -> Option<&ConfigLayerEntry> {
        self.user_layer_index
            .and_then(|index| self.layers.get(index))
    }

    pub fn get_user_config_file(&self) -> Option<&AbsolutePathBuf> {
        let layer = self.get_active_user_layer()?;
        let ConfigLayerSource::User { file, .. } = &layer.name else {
            return None;
        };
        Some(file)
    }

    /// Returns all user config layers in the requested precedence order.
    ///
    /// With profile-v2 enabled, `LowestPrecedenceFirst` returns the base user
    /// config before the profile overlay, while `HighestPrecedenceFirst` returns
    /// the profile overlay before the base user config.
    pub fn get_user_layers(
        &self,
        ordering: ConfigLayerStackOrdering,
        include_disabled: bool,
    ) -> Vec<&ConfigLayerEntry> {
        self.get_layers(ordering, include_disabled)
            .into_iter()
            .filter(|layer| matches!(layer.name, ConfigLayerSource::User { .. }))
            .collect()
    }

    /// Returns whether any enabled ordinary layer defines `key` at its top level.
    ///
    /// This is a cheap presence check for callers that only need to decide whether
    /// constructing the full merged config can affect their result.
    pub fn enabled_layers_contain_top_level_key(&self, key: &str) -> bool {
        self.layers.iter().any(|layer| {
            !layer.is_disabled()
                && layer
                    .config
                    .as_table()
                    .is_some_and(|table| table.contains_key(key))
        })
    }

    pub fn requirements(&self) -> &ConfigRequirements {
        &self.requirements
    }

    pub fn requirements_toml(&self) -> &ConfigRequirementsToml {
        &self.requirements_toml
    }

    /// Creates a new [ConfigLayerStack] using the specified values to inject one
    /// user layer into the stack. If such a layer already exists, it is replaced;
    /// otherwise, it is inserted into the stack at the appropriate position
    /// based on precedence rules. When the stack has both base and profile-v2
    /// user layers, this updates only the layer whose file matches
    /// `config_toml`.
    pub fn with_user_config(&self, config_toml: &AbsolutePathBuf, user_config: TomlValue) -> Self {
        let profile = self.layers.iter().find_map(|layer| match &layer.name {
            ConfigLayerSource::User { file, profile } if file == config_toml => profile
                .as_deref()
                .and_then(|profile| profile.parse::<ProfileV2Name>().ok()),
            _ => None,
        });
        self.with_user_config_profile(config_toml, profile.as_ref(), user_config)
    }

    pub fn with_user_config_profile(
        &self,
        config_toml: &AbsolutePathBuf,
        profile: Option<&ProfileV2Name>,
        user_config: TomlValue,
    ) -> Self {
        let mut user_layer = ConfigLayerEntry::new(
            ConfigLayerSource::User {
                file: config_toml.clone(),
                profile: profile.map(ToString::to_string),
            },
            user_config,
        );

        let replaced_index = self.layers.iter().position(|layer| {
            matches!(
                &layer.name,
                ConfigLayerSource::User { file, .. } if file == config_toml
            )
        });
        if let Some(index) = replaced_index {
            user_layer.disabled_reason = self.layers[index].disabled_reason.clone();
        }
        let mut layers =
            Vec::with_capacity(self.layers.len() + usize::from(replaced_index.is_none()));
        layers.extend(
            self.layers
                .iter()
                .enumerate()
                .filter(|(index, _)| Some(*index) != replaced_index)
                .map(|(_, layer)| layer.clone()),
        );
        self.with_inserted_user_layers(layers, [user_layer])
    }

    /// Returns a new stack with the user layers copied from `other`, preserving
    /// every non-user layer already present in this stack.
    pub fn with_user_layer_from(&self, other: &Self) -> Self {
        let user_layers = other
            .layers
            .iter()
            .filter(|layer| matches!(layer.name, ConfigLayerSource::User { .. }))
            .cloned();
        let layers = self
            .layers
            .iter()
            .filter(|layer| !matches!(layer.name, ConfigLayerSource::User { .. }))
            .cloned()
            .collect::<Vec<_>>();
        self.with_inserted_user_layers(layers, user_layers)
    }

    fn with_inserted_user_layers(
        &self,
        mut layers: Vec<ConfigLayerEntry>,
        user_layers: impl IntoIterator<Item = ConfigLayerEntry>,
    ) -> Self {
        for user_layer in user_layers {
            insert_layer_by_precedence(&mut layers, user_layer);
        }
        let user_layer_index = layers
            .iter()
            .rposition(|layer| matches!(layer.name, ConfigLayerSource::User { .. }));
        Self {
            layers,
            user_layer_index,
            requirements: self.requirements.clone(),
            requirements_toml: self.requirements_toml.clone(),
            ignore_user_and_project_exec_policy_rules: self
                .ignore_user_and_project_exec_policy_rules,
            startup_warnings: self.startup_warnings.clone(),
            project_discovery: None,
        }
        .with_project_discovery_from(self)
    }

    /// Returns the merged config-layer view.
    ///
    /// This only merges ordinary config layers. Requirements are composed and
    /// tracked separately.
    pub fn effective_config(&self) -> TomlValue {
        let mut merged = TomlValue::Table(toml::map::Map::new());
        for layer in self.get_layers(
            ConfigLayerStackOrdering::LowestPrecedenceFirst,
            /*include_disabled*/ false,
        ) {
            merge_toml_values(&mut merged, &layer.config);
        }
        merged
    }

    /// The app server appends request overrides to the CLI layer. Retain their
    /// parsed feature paths, never values, on that layer across session rebuilds.
    pub fn record_request_feature_overrides(&mut self, paths: Vec<Vec<String>>) {
        if let Some(layer) = self.layers.iter_mut().find(|layer| {
            matches!(layer.name, ConfigLayerSource::SessionFlags)
                && !matches!(layer.session_flag_overlay, Some(SessionFlagOverlay::ThreadConfig))
        }) {
            layer.session_flag_overlay = Some(SessionFlagOverlay::Request(paths));
        }
    }

    /// Locate the highest-precedence declaration of an effective feature.
    /// Structured settings have only leaf entries in the general origins map.
    pub fn feature_warning_origin(&self, key: &str) -> Option<String> {
        let layer = self.layers.iter().rev().find(|layer| {
            !layer.is_disabled()
                && layer.config.get("features").and_then(|table| table.get(key)).is_some()
        })?;
        match &layer.name {
            ConfigLayerSource::User { profile: None, .. } => None,
            ConfigLayerSource::SessionFlags => {
                let producer = match &layer.session_flag_overlay {
                    Some(SessionFlagOverlay::ThreadConfig) => "thread config",
                    // A request can replace the entire features table or set
                    // one feature (including a dotted subfield) within it.
                    Some(SessionFlagOverlay::Request(paths))
                        if paths.iter().any(|path| {
                            path.first().is_some_and(|root| root == "features")
                                && path.get(1).is_none_or(|feature| feature == key)
                        }) => "app-server request",
                    Some(SessionFlagOverlay::Request(_)) | None => "CLI overrides",
                };
                Some(format!("session-flags: {producer}"))
            }
            source => Some(crate::format_config_layer_source(source, crate::CONFIG_TOML_FILE)),
        }
    }

    /// Returns field origins for the merged config-layer view.
    ///
    /// Map paths use `config_origin_key`; array indices use `[index]` components.
    /// Requirement sources are tracked separately and are not included here.
    pub fn origins(&self) -> HashMap<String, ConfigLayerMetadata> {
        self.origins_for_effective_config(&self.effective_config())
    }

    /// Field origins for an effective view already merged from this stack.
    /// Reusing that same immutable view preserves replacement-leaf pruning.
    pub fn origins_for_effective_config(
        &self,
        effective_config: &TomlValue,
    ) -> HashMap<String, ConfigLayerMetadata> {
        let mut origins = HashMap::new();
        let mut path = Vec::new();

        for layer in self.get_layers(
            ConfigLayerStackOrdering::LowestPrecedenceFirst,
            /*include_disabled*/ false,
        ) {
            let metadata = layer.metadata();
            record_origins(&layer.config, &metadata, &mut path, &mut origins);
        }

        // Arrays and type-changing overlays replace whole subtrees, unlike
        // table merges. Origins of removed leaves must not leak into config/read.
        let mut effective_paths = HashMap::new();
        record_origins(effective_config, &(), &mut path, &mut effective_paths);
        origins.retain(|key, _| effective_paths.contains_key(key));
        origins
    }

    /// Returns config layers from highest precedence to lowest precedence.
    ///
    /// Requirement sources are tracked separately and are not included here.
    pub fn layers_high_to_low(&self) -> Vec<&ConfigLayerEntry> {
        self.get_layers(
            ConfigLayerStackOrdering::HighestPrecedenceFirst,
            /*include_disabled*/ false,
        )
    }

    /// Returns config layers in the requested precedence order.
    ///
    /// Requirement sources are tracked separately and are not included here.
    pub fn get_layers(
        &self,
        ordering: ConfigLayerStackOrdering,
        include_disabled: bool,
    ) -> Vec<&ConfigLayerEntry> {
        let mut layers: Vec<&ConfigLayerEntry> = self
            .layers
            .iter()
            .filter(|layer| include_disabled || !layer.is_disabled())
            .collect();
        if ordering == ConfigLayerStackOrdering::HighestPrecedenceFirst {
            layers.reverse();
        }
        layers
    }
}

/// Insert after peers so later layers win within the same precedence tier.
pub(crate) fn insert_layer_by_precedence(
    layers: &mut Vec<ConfigLayerEntry>,
    layer: ConfigLayerEntry,
) {
    match layers
        .iter()
        .position(|existing| existing.name.precedence() > layer.name.precedence())
    {
        Some(index) => layers.insert(index, layer),
        None => layers.push(layer),
    }
}

/// Ensures precedence ordering of config layers is correct. Returns the index
/// of the active user config layer, if any.
fn verify_layer_ordering(layers: &[ConfigLayerEntry]) -> std::io::Result<Option<usize>> {
    if !layers.iter().map(|layer| layer.name.precedence()).is_sorted() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "config layers are not in correct precedence order",
        ));
    }

    // The previous check ensured `layers` is sorted by precedence, so now we
    // further verify that project layers are ordered from root to cwd. Multiple
    // user layers are allowed so a profile override can layer on top of the base
    // user config.
    let mut user_layer_index: Option<usize> = None;
    let mut previous_project_dot_codex_folder: Option<&AbsolutePathBuf> = None;
    for (index, layer) in layers.iter().enumerate() {
        if matches!(layer.name, ConfigLayerSource::User { .. }) {
            user_layer_index = Some(index);
        }

        if let ConfigLayerSource::Project {
            dot_codex_folder: current_project_dot_codex_folder,
        } = &layer.name
        {
            if let Some(previous) = previous_project_dot_codex_folder {
                let Some(parent) = previous.as_path().parent() else {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "project layer has no parent directory",
                    ));
                };
                if previous == current_project_dot_codex_folder
                    || !current_project_dot_codex_folder
                        .as_path()
                        .ancestors()
                        .any(|ancestor| ancestor == parent)
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "project layers are not ordered from root to cwd",
                    ));
                }
            }
            previous_project_dot_codex_folder = Some(current_project_dot_codex_folder);
        }
    }

    Ok(user_layer_index)
}
