//! Owns whether a project directory is trusted, with the explanation shown when it is not.

use std::io;
use std::path::Path;

use codex_file_system::ExecutorFileSystem;
use codex_git_utils::resolve_root_git_project_for_trust_from_checkout;
use codex_protocol::config_types::TrustLevel;
use codex_utils_absolute_path::AbsolutePathBuf;

use crate::config_toml::ProjectConfig;
use crate::config_toml::ProjectLookup;
use crate::config_toml::normalize_project_lookup_key;
use crate::config_toml::normalized_project_lookup_keys;
use super::discovery::find_git_checkout_root;
use super::discovery::find_project_root;

pub(in crate::loader) struct ProjectTrustContext {
    pub(in crate::loader) project_root: AbsolutePathBuf,
    /// Whether `project_root` came from a marker rather than falling back to `cwd`.
    pub(in crate::loader) has_project_root_marker: bool,
    project_root_key: String,
    project_root_lookup_keys: Vec<String>,
    pub(in crate::loader) checkout_root: Option<AbsolutePathBuf>,
    pub(in crate::loader) repo_root: Option<AbsolutePathBuf>,
    repo_root_key: Option<String>,
    repo_root_lookup_keys: Option<Vec<String>>,
    projects_trust: ProjectLookup<'static, TrustLevel>,
    user_config_file: AbsolutePathBuf,
}

pub(super) struct ProjectTrustDecision {
    trust_level: Option<TrustLevel>,
    trust_key: String,
}

impl ProjectTrustDecision {
    pub(super) fn is_trusted(&self) -> bool {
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

    /// The entry that picks the default approval policy, in the order of `decision_for_dir`.
    pub(in crate::loader) fn active_project_lookup_keys_for_cwd(&self, cwd: &AbsolutePathBuf) -> Vec<String> {
        let mut lookup_keys = normalized_project_lookup_keys(cwd.as_path());
        let repo_root_lookup_keys = self.repo_root_lookup_keys.as_deref().unwrap_or_default();
        // A trusted project root loads its config, but does not relax approvals in a
        // repository that is marked untrusted.
        let repo_is_untrusted = self
            .decision_for_lookup_keys(repo_root_lookup_keys.iter().cloned())
            .is_some_and(|decision| decision.trust_level == Some(TrustLevel::Untrusted));
        let project_root_is_trusted = self
            .decision_for_lookup_keys(self.project_root_lookup_keys.iter().cloned())
            .is_some_and(|decision| decision.is_trusted());
        let project_root_lookup_keys = if repo_is_untrusted && project_root_is_trusted {
            &[]
        } else {
            self.project_root_lookup_keys.as_slice()
        };
        for key in project_root_lookup_keys.iter().chain(repo_root_lookup_keys) {
            if !lookup_keys.contains(key) {
                lookup_keys.push(key.clone());
            }
        }
        lookup_keys
    }

    pub(super) fn decision_for_dir(&self, dir: &AbsolutePathBuf) -> ProjectTrustDecision {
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

    pub(super) fn disabled_reason_for_decision(&self, decision: &ProjectTrustDecision) -> Option<String> {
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
}

pub(in crate::loader) async fn project_trust_context(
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
