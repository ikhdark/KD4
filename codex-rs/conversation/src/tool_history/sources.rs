//! Source dependency identity, workspace observation registration and freshness invalidation.

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use codex_protocol::models::ResponseItem;
use serde::Deserialize;
use serde::Serialize;

use super::ToolHistoryState;
use super::WorkspaceEvidenceObservation;
use super::canonical_textual_output_identity;
use super::response_item_output_success;
use super::sha256;
use super::tool_observes_workspace;

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct SourceDependencyV1 {
    pub path: String,
    pub recursive: bool,
    // Absent when the path has no URI form. The label above is folded and
    // lossy: never use it as an operational locator.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locator_uri: Option<String>,
}

impl SourceDependencyV1 {
    pub fn new(path: &Path, recursive: bool) -> Self {
        Self {
            path: normalized_source_path(path),
            recursive,
            locator_uri: codex_utils_path_uri::PathUri::from_host_native_path(path)
                .ok()
                .map(|uri| uri.to_string()),
        }
    }

    /// The path to read, if it has a URI form.
    pub fn locator(&self) -> Option<PathBuf> {
        let uri = self.locator_uri.as_deref()?.parse::<codex_utils_path_uri::PathUri>().ok()?;
        uri.to_abs_path().ok().map(|path| path.to_path_buf())
    }

    pub fn is_affected_by(&self, changed_paths: &BTreeSet<PathBuf>) -> bool {
        let changed = changed_paths.iter().map(|path| source_path_key(path)).collect();
        affected_paths_overlap_dependency(&changed, self)
    }
}

impl WorkspaceEvidenceObservation {
    pub fn from_response_item_with_freshness(
        item: &ResponseItem,
        source_dependencies: BTreeSet<SourceDependencyV1>,
        source_dependencies_current: bool,
    ) -> Option<Self> {
        let source_dependencies_current = source_dependencies_current
            && source_dependencies
                .iter()
                .all(|dependency| dependency.locator_uri.is_some());
        let (call_id, output) = canonical_textual_output_identity(item)?;
        Some(Self {
            call_id: call_id.to_string(),
            output_sha256: sha256(output.as_bytes()),
            successful: response_item_output_success(item) != Some(false),
            source_dependencies,
            source_scope_complete: false,
            source_dependencies_current,
        })
    }

    pub fn with_source_scope_complete(mut self, complete: bool) -> Self {
        self.source_scope_complete = complete;
        self
    }
}

impl ToolHistoryState {
    /// The files and directories behind every output that still counts as current.
    pub fn current_source_dependencies(&self) -> BTreeSet<SourceDependencyV1> {
        let candidates = self
            .candidates
            .values()
            .filter(|candidate| candidate.source_dependencies_current)
            .map(|candidate| &candidate.source_dependencies);
        let observations = self
            .workspace_evidence
            .values()
            .chain(
                self.code_mode_nested_evidence
                    .values()
                    .flat_map(|results| results.values().map(|result| &result.observation)),
            )
            .filter(|observation| observation.source_dependencies_current)
            .map(|observation| &observation.source_dependencies);
        candidates.chain(observations).flatten().cloned().collect()
    }

    pub fn invalidate_source_dependencies_excluding_call_ids(
        &mut self,
        affected_paths: Option<&BTreeSet<PathBuf>>,
        excluded_call_ids: &BTreeSet<String>,
    ) -> bool {
        let normalized_affected = affected_paths.map(|paths| {
            paths
                .iter()
                .map(|path| source_path_key(path))
                .collect::<BTreeSet<_>>()
        });
        let mut changed = false;
        for (call_id, candidate) in &mut self.candidates {
            if excluded_call_ids.contains(call_id) {
                continue;
            }
            if !candidate.source_dependencies_current {
                continue;
            }
            let affected = if candidate.source_dependencies.is_empty() {
                tool_observes_workspace(&candidate.tool_identity)
            } else {
                normalized_affected.as_ref().is_none_or(|paths| {
                    candidate
                        .source_dependencies
                        .iter()
                        .any(|dependency| affected_paths_overlap_dependency(paths, dependency))
                })
            };
            if affected {
                candidate.source_dependencies_current = false;
                changed = true;
            }
        }
        let mut stale_calls = BTreeSet::new();
        for observation in self.workspace_evidence.values_mut().chain(
            self.code_mode_nested_evidence
                .values_mut()
                .flat_map(|results| results.values_mut().map(|result| &mut result.observation)),
        ) {
            if excluded_call_ids.contains(&observation.call_id) {
                continue;
            }
            if !observation.source_dependencies_current {
                stale_calls.insert(observation.call_id.clone());
                continue;
            }
            let affected = !observation.source_scope_complete
                || observation.source_dependencies.is_empty()
                || normalized_affected.as_ref().is_none_or(|paths| {
                    observation
                        .source_dependencies
                        .iter()
                        .any(|dependency| affected_paths_overlap_dependency(paths, dependency))
                });
            if affected {
                observation.source_dependencies_current = false;
                stale_calls.insert(observation.call_id.clone());
                changed = true;
            }
        }
        for (parent, children) in &self.code_mode_nested_evidence {
            if !excluded_call_ids.contains(parent)
                && children.keys().any(|child| stale_calls.contains(child))
                && let Some(observation) = self.workspace_evidence.get_mut(parent)
            {
                changed |= std::mem::replace(&mut observation.source_dependencies_current, false);
            }
        }
        for (call_id, observation) in &self.workspace_evidence {
            if !observation.source_dependencies_current && !excluded_call_ids.contains(call_id) {
                stale_calls.insert(call_id.clone());
            }
        }
        for call_id in stale_calls {
            if let Some(candidate) = self.candidates.get_mut(&call_id)
                && std::mem::replace(&mut candidate.source_dependencies_current, false)
            {
                changed = true;
            }
        }
        changed
    }

    pub(super) fn register_workspace_evidence_if_changed(
        &mut self,
        mut observation: WorkspaceEvidenceObservation,
    ) -> bool {
        if self.code_mode_nested_evidence.get(&observation.call_id).is_some_and(|children| {
            children.values().any(|child| {
                !self.workspace_evidence.get(&child.observation.call_id)
                    .unwrap_or(&child.observation).source_dependencies_current
            })
        }) {
            observation.source_dependencies_current = false;
        }
        if !self.candidates.contains_key(&observation.call_id)
            && !self.workspace_evidence.contains_key(&observation.call_id)
        {
            self.observation_order.push(observation.call_id.clone());
        }
        let call_id = observation.call_id.clone();
        let (current, mut changed) = match self.workspace_evidence.entry(call_id.clone()) {
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                // Re-registering the same acquired output is not a new read.
                let current = &mut entry.get_mut().source_dependencies_current;
                let old = *current;
                *current &= observation.source_dependencies_current;
                (*current, old != *current)
            }
            std::collections::btree_map::Entry::Vacant(entry) => {
                (entry.insert(observation).source_dependencies_current, true)
            }
        };
        if !current
            && let Some(candidate) = self.candidates.get_mut(&call_id)
            && std::mem::replace(&mut candidate.source_dependencies_current, false)
        {
            changed = true;
        }
        changed
    }

    pub(super) fn register_non_workspace_code_mode_call_if_changed(&mut self, call_id: String) -> bool {
        self.workspace_evidence.remove(&call_id).is_some()
    }
}

/// Overlap-comparison key for an affected path. Windows file systems are
/// case-insensitive by default, so keys fold case there even though the
/// persisted locator preserves it.
pub fn source_path_key(path: &Path) -> String {
    normalized_source_path(path).to_ascii_lowercase()
}

/// The same comparison key for an already normalized locator.
pub(crate) fn source_locator_key(locator: &str) -> String {
    locator.to_ascii_lowercase()
}

/// The path is displayed and persisted as a locator, not a folded key.
fn normalized_source_path(path: &Path) -> String {
    let mut lexical = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => match lexical.components().next_back() {
                Some(std::path::Component::Normal(_)) => {
                    lexical.pop();
                }
                Some(std::path::Component::ParentDir) | None if !path.is_absolute() => {
                    lexical.push(component.as_os_str());
                }
                _ => {}
            },
            _ => lexical.push(component.as_os_str()),
        }
    }
    let normalized = lexical.to_string_lossy().replace('\\', "/");

    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        normalized
    } else {
        trimmed.to_string()
    }
}

pub(crate) fn source_dependency_overlaps(dependency: &SourceDependencyV1, changed: &str) -> bool {
    let dependency_key = source_locator_key(&dependency.path);
    let dependency_path: &str = &dependency_key;
    let changed_key = source_locator_key(changed);
    let changed: &str = &changed_key;
    changed == dependency_path
        || dependency.recursive
            && changed
                .strip_prefix(dependency_path)
                .is_some_and(|suffix| dependency_path.ends_with('/') || suffix.starts_with('/'))
        || dependency_path
            .strip_prefix(changed)
            .is_some_and(|suffix| changed.ends_with('/') || suffix.starts_with('/'))
}

/// `affected_paths` holds `source_path_key` values.
fn affected_paths_overlap_dependency(
    affected_paths: &BTreeSet<String>,
    dependency: &SourceDependencyV1,
) -> bool {
    let dependency_key = source_locator_key(&dependency.path);
    let dependency_path: &str = &dependency_key;
    if affected_paths.contains(dependency_path) {
        return true;
    }
    if dependency.recursive {
        let descendant_prefix = format!("{}/", dependency_path.trim_end_matches('/'));
        if affected_paths
            .range(descendant_prefix.clone()..)
            .next()
            .is_some_and(|path| path.starts_with(&descendant_prefix))
        {
            return true;
        }
    }

    let mut ancestor = dependency_path;
    while let Some((parent, _)) = ancestor.rsplit_once('/') {
        if affected_paths.contains(parent) {
            return true;
        }
        if parent.is_empty() {
            return affected_paths.contains("/");
        }
        ancestor = parent;
    }
    false
}
