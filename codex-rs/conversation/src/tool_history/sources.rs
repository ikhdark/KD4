//! Source dependency identity, workspace observation registration and freshness invalidation.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use codex_protocol::models::ResponseItem;
use serde::Deserialize;
use serde::Serialize;

use crate::workspace::WorkspaceEvidenceIdentity;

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
    // Older records contain only a folded/lossy label. Never promote that
    // label back into an operational locator after restoring history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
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
}

impl WorkspaceEvidenceObservation {
    fn has_complete_source_scope(&self) -> bool {
        self.source_scope_complete && self.source_scope_version == 2
    }

    pub fn from_response_item_with_freshness(
        revision: Option<WorkspaceEvidenceIdentity>,
        item: &ResponseItem,
        source_dependencies: BTreeSet<SourceDependencyV1>,
        source_dependencies_current: bool,
    ) -> Option<Self> {
        let source_dependencies_current = source_dependencies_current
            && source_dependencies
                .iter()
                .all(|dependency| dependency.locator_uri.is_some())
            && revision
                .as_ref()
                .is_none_or(|identity| !identity.unavailable);
        let (call_id, output) = canonical_textual_output_identity(item)?;
        Some(Self {
            call_id: call_id.to_string(),
            output_sha256: sha256(output.as_bytes()),
            successful: response_item_output_success(item) != Some(false),
            revision,
            source_dependencies,
            source_scope_complete: false,
            source_scope_version: 2,
            source_dependencies_current,
        })
    }

    pub fn with_source_scope_complete(mut self, complete: bool) -> Self {
        self.source_scope_complete = complete;
        self.source_scope_version = 2;
        self
    }
}

impl ToolHistoryState {
    pub fn invalidate_source_dependencies_excluding_call_ids(
        &mut self,
        affected_paths: Option<&BTreeSet<PathBuf>>,
        current_workspace_identity: Option<&WorkspaceEvidenceIdentity>,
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
                candidate.refresh_receipt_after_source_invalidation();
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
            let affected = !observation.has_complete_source_scope()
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
            } else if observation.revision.as_ref() != current_workspace_identity {
                // An exact, disjoint mutation is the proof that permits this
                // dependency-scoped result to advance to the new repository
                // identity. Unobserved external identity changes still fail closed.
                observation.revision = current_workspace_identity.cloned();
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
                candidate.refresh_receipt_after_source_invalidation();
                changed = true;
            }
        }
        changed
    }

    pub fn register_workspace_evidence(&mut self, observation: WorkspaceEvidenceObservation) {
        self.register_workspace_evidence_if_changed(observation);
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
            candidate.refresh_receipt_after_source_invalidation();
            changed = true;
        }
        changed
    }

    pub(super) fn register_non_workspace_code_mode_call_if_changed(&mut self, call_id: String) -> bool {
        self.workspace_evidence.remove(&call_id).is_some()
    }
}

fn normalized_source_path(path: &Path) -> String {
    // The path is displayed and persisted as a locator, not a folded key.
    normalized_source_path_with_case_sensitivity(path, true)
}

/// Overlap-comparison key for an affected path. Windows file systems are
/// case-insensitive by default, so keys fold case there even though the
/// persisted locator preserves it.
pub fn source_path_key(path: &Path) -> String {
    normalized_source_path_with_case_sensitivity(path, cfg!(not(windows)))
}

/// The same comparison key for an already normalized locator.
pub(crate) fn source_locator_key(locator: &str) -> Cow<'_, str> {
    if cfg!(windows) {
        Cow::Owned(locator.to_ascii_lowercase())
    } else {
        Cow::Borrowed(locator)
    }
}

fn normalized_source_path_with_case_sensitivity(path: &Path, case_sensitive: bool) -> String {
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

    let normalized = if case_sensitive {
        normalized
    } else {
        normalized.to_ascii_lowercase()
    };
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
