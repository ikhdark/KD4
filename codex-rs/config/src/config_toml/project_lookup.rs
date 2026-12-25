//! Owns matching a directory to its stored [projects] entry, including path aliases.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

use codex_utils_absolute_path::normalize_for_native_workdir;
use codex_utils_absolute_path::normalize_for_path_comparison;

use super::ConfigToml;
use super::ProjectConfig;

impl ConfigToml {
    /// Resolves the cwd to an existing project, or returns None if ConfigToml
    /// does not contain a project corresponding to cwd or the resolved git repo
    /// root for cwd.
    pub fn get_active_project(
        &self,
        resolved_cwd: &Path,
        repo_root: Option<&Path>,
    ) -> Option<ProjectConfig> {
        let projects = self.active_project_map()?;
        let mut lookup_keys = normalized_project_lookup_keys(resolved_cwd);
        if let Some(project) = lookup_keys.first().and_then(|key| projects.get(key)) {
            return Some(project.clone());
        }
        if let Some(repo_root) = repo_root {
            lookup_keys.extend(normalized_project_lookup_keys(repo_root));
        }
        find_project_for_lookup_keys(projects, &lookup_keys).cloned()
    }

    /// Resolves an active project from path keys already normalized by config loading.
    pub fn get_active_project_for_lookup_keys(
        &self,
        lookup_keys: &[String],
    ) -> Option<ProjectConfig> {
        find_project_for_lookup_keys(self.active_project_map()?, lookup_keys).cloned()
    }

    fn active_project_map(&self) -> Option<&HashMap<String, ProjectConfig>> {
        self.projects.as_ref().filter(|projects| !projects.is_empty())
    }
}

fn find_project_for_lookup_keys<'a>(
    projects: &'a HashMap<String, ProjectConfig>,
    lookup_keys: &[String],
) -> Option<&'a ProjectConfig> {
    let (fallback_keys, exact) = lookup_keys
        .iter()
        .enumerate()
        .find_map(|(index, key)| projects.get(key).map(|project| (&lookup_keys[..index], project)))
        .map_or((lookup_keys, None), |(keys, project)| (keys, Some(project)));
    if fallback_keys.is_empty() {
        return exact;
    }

    // Only index the requested aliases. Canonicalize stored paths live rather
    // than retaining either positive or negative filesystem results across calls.
    let mut priority = HashMap::with_capacity(fallback_keys.len());
    for (index, key) in fallback_keys.iter().enumerate() {
        priority.entry(key.as_str()).or_insert(index);
    }
    let mut best = None::<(usize, &str, &ProjectConfig)>;
    for (key, project) in projects {
        let canonical = normalize_for_path_comparison(Path::new(key)).ok();
        let canonical_index = canonical.as_ref().and_then(|path| {
            priority
                .get(normalize_project_lookup_key(&path.to_string_lossy()).as_str())
                .copied()
        });
        let raw_index = priority
            .get(normalize_project_lookup_key(key).as_str())
            .copied();
        if let Some(index) = canonical_index.into_iter().chain(raw_index).min()
            && best.is_none_or(|(best_index, best_key, _)| (index, key.as_str()) < (best_index, best_key))
        {
            // Preserve per-query exact priority and the sorted stored-key tie break.
            best = Some((index, key.as_str(), project));
        }
    }
    best.map(|(_, _, project)| project).or(exact)
}

/// Canonicalize the path and convert it to a string to be used as a key in the
/// projects trust map. On Windows, strips UNC, when possible, to try to ensure
/// that different paths that point to the same location have the same key.
pub(crate) fn normalized_project_lookup_keys(path: &Path) -> Vec<String> {
    let normalized_path = normalize_project_lookup_key(&path.to_string_lossy());
    let normalized_canonical_path = normalize_project_lookup_key(
        &normalize_for_path_comparison(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy(),
    );
    if normalized_path == normalized_canonical_path {
        vec![normalized_canonical_path]
    } else {
        vec![normalized_canonical_path, normalized_path]
    }
}

/// Preserves path case and drops a Windows verbatim prefix wherever the ordinary
/// spelling names the same location. The canonical key therefore stays in the `C:\...` form users
/// write, and `\\?\` keys persisted by earlier builds still match.
pub(crate) fn normalize_project_lookup_key(key: &str) -> String {
    normalize_for_native_workdir(key)
        .to_string_lossy()
        .into_owned()
}

pub(crate) struct ProjectLookup<'a, T: Clone> {
    exact: Cow<'a, HashMap<String, T>>,
    normalized: OnceLock<BTreeMap<String, String>>,
}

impl<T: Clone> ProjectLookup<'static, T> {
    pub(crate) fn new(exact: HashMap<String, T>) -> Self {
        Self {
            exact: Cow::Owned(exact),
            normalized: OnceLock::new(),
        }
    }
}

impl<'a, T: Clone> ProjectLookup<'a, T> {
    pub(crate) fn get(&self, lookup_key: &str) -> Option<(&str, &T)> {
        if let Some((key, value)) = self.exact.get_key_value(lookup_key) {
            return Some((key.as_str(), value));
        }
        // Exact spelling has priority and needs no filesystem equivalence work.
        // Build the deterministic fallback only when a lookup actually needs it.
        let normalized = self.normalized.get_or_init(|| {
            let mut keys = self.exact.keys().cloned().collect::<Vec<_>>();
            keys.sort();
            let mut normalized = BTreeMap::new();
            for key in keys {
                // Do not case-fold: Windows supports case-sensitive directories.
                if let Ok(canonical) = normalize_for_path_comparison(Path::new(&key)) {
                    normalized
                        .entry(normalize_project_lookup_key(&canonical.to_string_lossy()))
                        .or_insert_with(|| key.clone());
                }
                normalized
                    .entry(normalize_project_lookup_key(&key))
                    .or_insert(key);
            }
            normalized
        });
        let key = normalized.get(lookup_key)?;
        self.exact
            .get_key_value(key)
            .map(|(key, value)| (key.as_str(), value))
    }
}
