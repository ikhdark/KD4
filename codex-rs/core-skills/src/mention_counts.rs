use std::collections::HashMap;
use std::collections::HashSet;

use super::SkillMetadata;
use codex_utils_absolute_path::AbsolutePathBuf;

pub(crate) fn is_skill_enabled(
    skill: &SkillMetadata,
    disabled_paths: &HashSet<AbsolutePathBuf>,
) -> bool {
    // Native configuration cannot disable a same-path skill owned by another provider.
    skill.source.is_some() || !disabled_paths.contains(&skill.path_to_skills_md)
}

/// Counts how often each skill name appears (exact and ASCII-lowercase), excluding disabled host skills.
pub fn build_skill_name_counts(
    skills: &[SkillMetadata],
    disabled_paths: &HashSet<AbsolutePathBuf>,
) -> (HashMap<String, usize>, HashMap<String, usize>) {
    let mut exact_counts: HashMap<String, usize> = HashMap::new();
    let mut lower_counts: HashMap<String, usize> = HashMap::new();
    for skill in skills {
        if !is_skill_enabled(skill, disabled_paths) {
            continue;
        }
        *exact_counts.entry(skill.name.clone()).or_insert(0) += 1;
        *lower_counts
            .entry(skill.name.to_ascii_lowercase())
            .or_insert(0) += 1;
    }
    (exact_counts, lower_counts)
}
