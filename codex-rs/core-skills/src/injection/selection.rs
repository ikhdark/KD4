//! Resolve explicit skill inputs against enabled catalog owners and native aliases.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;

use crate::SKILL_CATALOG_LOCATOR_PREFIX;
use crate::SkillMetadata;
use crate::build_skill_name_counts;
use crate::model::is_skill_enabled;
use crate::skill_catalog_id;
use crate::tool_mentions::SKILL_PATH_PREFIX;
use crate::tool_mentions::ToolMentionKind;
use crate::tool_mentions::extract_tool_mentions;
use crate::tool_mentions::is_catalog_locator;
use crate::tool_mentions::normalize_skill_path;
use crate::tool_mentions::tool_kind_for_path;
use codex_protocol::user_input::UserInput;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::normalize_for_native_workdir;

pub(super) fn native_skill_path(path: &Path) -> PathBuf {
    // Use native comparison rules without bypassing authority via filesystem
    // canonicalization or folding case in case-sensitive Windows directories.
    normalize_for_native_workdir(path)
}

/// Compare two native path aliases without changing POSIX backslashes.
pub fn host_skill_paths_match(left: &str, right: &str) -> bool {
    native_skill_path(Path::new(left)) == native_skill_path(Path::new(right))
}

/// Unavailable structured inputs reported by the final, merged skill owner.
#[derive(Clone, Default)]
pub struct UnresolvedSkillSelections(pub Vec<String>);

/// Collect explicitly mentioned skills from structured and text mentions.
///
/// Structured selections are resolved first. Bare paths are aliases, not
/// owner identities: only one enabled owner may match. Owner-bound catalog
/// links resolve directly, while plain names must also exclude connector slugs.
/// Keep catalog order for text links and names, with explicit links first.
pub fn collect_explicit_skill_mentions(
    inputs: &[UserInput],
    skills: &[SkillMetadata],
    disabled_paths: &HashSet<AbsolutePathBuf>,
    connector_slug_counts: &HashMap<String, usize>,
) -> Result<Vec<SkillMetadata>, Vec<String>> {
    let text_mentions: Vec<_> = inputs
        .iter()
        .filter_map(|input| match input {
            UserInput::Text { text, .. } => Some(extract_tool_mentions(text)),
            _ => None,
        })
        .filter(|mentions| {
            !mentions.plain_names.is_empty() || mentions.paths().any(is_skill_path_candidate)
        })
        .collect();
    let has_qualified_input = inputs.iter().any(|input| match input {
        UserInput::Skill { .. } => true,
        UserInput::Mention { path, .. } => tool_kind_for_path(path) == ToolMentionKind::Skill,
        _ => false,
    }) || text_mentions.iter().any(|mentions| mentions.paths().any(is_skill_path_candidate));
    if !has_qualified_input && text_mentions.is_empty() {
        return Ok(Vec::new());
    }

    let skill_name_counts = build_skill_name_counts(skills, disabled_paths).0;
    let path_index = SkillSelectionPaths::new(skills, disabled_paths, has_qualified_input);
    let mut selected: Vec<SkillMetadata> = Vec::new();
    let mut seen = HashSet::new();
    let mut blocked_plain_names = HashSet::new();
    let mut unresolved = Vec::new();

    for input in inputs {
        let (name, matched, display, required) = match input {
            UserInput::Skill { name, path } => {
                let matched = if let Some(locator) = path
                    .to_str()
                    .filter(|path| is_catalog_locator(path) || path.starts_with(SKILL_PATH_PREFIX))
                {
                    path_index.resolve(locator)
                } else {
                    let Ok(absolute) = AbsolutePathBuf::relative_to_current_dir(path) else {
                        unresolved.push(format!(
                            "Selected skill `{name}` has an invalid path: {}",
                            path.display()
                        ));
                        continue;
                    };
                    path_index.resolve_native(absolute.as_path())
                };
                (name.as_str(), matched, path.to_string_lossy(), true)
            }
            UserInput::Mention { name, path } if tool_kind_for_path(path) == ToolMentionKind::Skill => {
                (name.as_str(), path_index.resolve(path), std::borrow::Cow::Borrowed(path.as_str()), false)
            }
            _ => continue,
        };
        blocked_plain_names.insert(name);
        if let Some(index) = matched {
            if seen.insert(index) {
                selected.push(skills[index].clone());
            }
        } else if required {
            unresolved.push(format!(
                "Selected skill `{name}` at {display} is unavailable, disabled, or ambiguous"
            ));
        }
    }
    if !unresolved.is_empty() {
        return Err(unresolved);
    }

    for mentions in &text_mentions {
        blocked_plain_names.extend(mentions.linked_paths().filter_map(|(name, path)| {
            match tool_kind_for_path(path) {
                ToolMentionKind::Skill => Some(name),
                ToolMentionKind::Other if path_index.resolve(path).is_some() => Some(name),
                _ => None,
            }
        }));
    }
    for mentions in text_mentions {
        let mut links: Vec<_> = mentions
            .paths()
            .filter(|path| is_skill_path_candidate(path))
            .filter_map(|path| path_index.resolve(path))
            .collect();
        links.sort_unstable();
        for index in links {
            if seen.insert(index) {
                selected.push(skills[index].clone());
            }
        }
        for (index, skill) in skills.iter().enumerate() {
            if !path_index.enabled.contains(&index)
                || seen.contains(&index)
                || blocked_plain_names.contains(skill.name.as_str())
                || !mentions.plain_names.contains(skill.name.as_str())
            {
                continue;
            }
            let skill_count = skill_name_counts.get(&skill.name).copied().unwrap_or(0);
            let connector_count = connector_slug_counts
                .get(&skill.name.to_ascii_lowercase())
                .copied()
                .unwrap_or(0);
            if skill_count == 1 && connector_count == 0 && seen.insert(index) {
                selected.push(skill.clone());
            }
        }
    }
    Ok(selected)
}

fn is_skill_path_candidate(path: &str) -> bool {
    !matches!(
        tool_kind_for_path(path),
        ToolMentionKind::App | ToolMentionKind::Mcp | ToolMentionKind::Plugin
    )
}

struct SkillSelectionPaths<'a> {
    skills: &'a [SkillMetadata],
    disabled_paths: HashSet<PathBuf>,
    enabled: HashSet<usize>,
    catalogs: HashMap<String, usize>,
    // None means the alias names more than one enabled owner.
    aliases: HashMap<PathBuf, Option<usize>>,
}

impl<'a> SkillSelectionPaths<'a> {
    fn new(
        skills: &'a [SkillMetadata],
        disabled_paths: &HashSet<AbsolutePathBuf>,
        include_paths: bool,
    ) -> Self {
        let mut paths = Self {
            skills,
            disabled_paths: if include_paths {
                disabled_paths
                    .iter()
                    .map(|path| native_skill_path(path.as_path()))
                    .collect()
            } else {
                HashSet::new()
            },
            enabled: HashSet::new(),
            catalogs: HashMap::new(),
            aliases: HashMap::new(),
        };
        for (index, skill) in skills.iter().enumerate() {
            if !is_skill_enabled(skill, disabled_paths) {
                continue;
            }
            if !include_paths {
                paths.enabled.insert(index);
                continue;
            }
            let representative = *paths.catalogs.entry(skill_catalog_id(skill)).or_insert(index);
            paths.enabled.insert(representative);
            for path in std::iter::once(&skill.path_to_skills_md).chain(&skill.discovery_paths) {
                paths.aliases.entry(native_skill_path(path.as_path()))
                    .and_modify(|existing| {
                        if *existing != Some(representative) {
                            *existing = None;
                        }
                    })
                    .or_insert(Some(representative));
            }
        }
        paths
    }

    fn resolve(&self, locator: &str) -> Option<usize> {
        if is_catalog_locator(locator) {
            return self.catalogs.get(locator.strip_prefix(SKILL_CATALOG_LOCATOR_PREFIX)?).copied();
        }
        self.resolve_native(Path::new(normalize_skill_path(locator)))
    }

    fn resolve_native(&self, path: &Path) -> Option<usize> {
        let path = native_skill_path(path);
        let index = (*self.aliases.get(&path)?)?;
        (self.skills[index].source.is_some() || !self.disabled_paths.contains(&path))
            .then_some(index)
    }
}
