//! Owns the project boundary evidence attached to a layer stack, including when it may be reused.

use codex_file_system::ExecutorFileSystem;
use codex_file_system::FileSystemDiscoveryIdentity;
use codex_utils_absolute_path::AbsolutePathBuf;
use toml::Value as TomlValue;

use crate::ConfigLayerSource;
use super::ConfigLayerStack;
use super::super::merge::merge_toml_values;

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

impl ConfigLayerStack {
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
}
