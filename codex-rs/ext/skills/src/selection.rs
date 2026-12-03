use std::borrow::Cow;
use std::collections::HashSet;

use codex_core_skills::injection::ToolMentionKind;
use codex_core_skills::injection::extract_tool_mentions;
#[cfg(windows)]
use codex_core_skills::injection::host_skill_paths_match;
use codex_core_skills::injection::normalize_skill_path;
use codex_core_skills::injection::tool_kind_for_path;
use codex_protocol::user_input::UserInput;

use crate::catalog::SkillAuthority;
use crate::catalog::SharedSkillCatalog;
use crate::catalog::SkillCatalogEntry;
use crate::catalog::SkillPackageId;

/// Parse once, before discovery. Eligibility and resolution share the same
/// syntax, so escaped, literal, or non-skill links never trigger discovery.
#[derive(Default)]
pub(crate) struct SkillMentions<'a>(Vec<SkillMention<'a>>);

enum SkillMention<'a> {
    Path {
        name: Option<&'a str>,
        path: Cow<'a, str>,
        required: bool,
    },
    Plain(&'a str),
}

impl<'a> SkillMentions<'a> {
    pub(crate) fn collect(inputs: &'a [UserInput]) -> Self {
        let mut mentions = Vec::new();
        let mut qualified_names = HashSet::new();
        for input in inputs {
            match input {
                UserInput::Skill { name, path } => {
                    qualified_names.insert(name.as_str());
                    mentions.push(SkillMention::Path {
                        name: Some(name),
                        path: path.to_string_lossy(),
                        required: true,
                    });
                }
                UserInput::Mention { name, path }
                    if tool_kind_for_path(path) == ToolMentionKind::Skill =>
                {
                    qualified_names.insert(name.as_str());
                    mentions.push(SkillMention::Path {
                        name: Some(name),
                        path: Cow::Borrowed(path),
                        required: false,
                    });
                }
                _ => {}
            }
        }

        for input in inputs {
            let UserInput::Text { text, .. } = input else {
                continue;
            };
            let parsed = extract_tool_mentions(text);
            for (name, _) in parsed
                .linked_paths()
                .filter(|(_, path)| tool_kind_for_path(path) == ToolMentionKind::Skill)
            {
                qualified_names.insert(name);
            }
            let mut paths: Vec<_> = parsed.paths()
                .filter(|path| tool_kind_for_path(path) == ToolMentionKind::Skill)
                .collect();
            paths.sort_unstable();
            mentions.extend(paths.into_iter().map(|path| SkillMention::Path {
                name: None,
                path: Cow::Borrowed(path),
                required: false,
            }));
            let mut names: Vec<_> = parsed.plain_names().collect();
            names.sort_unstable();
            mentions.extend(names.into_iter().map(SkillMention::Plain));
        }
        let mut seen_names = HashSet::new();
        mentions.retain(|mention| match mention {
            SkillMention::Path { .. } => true,
            SkillMention::Plain(name) => !qualified_names.contains(name) && seen_names.insert(*name),
        });
        Self(mentions)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn resolve(
        self,
        catalog: &SharedSkillCatalog,
        complete: bool,
    ) -> Result<(Vec<SkillCatalogEntry>, Vec<String>), Vec<String>> {
        let catalog = CanonicalSkillCatalog::new(catalog);
        let mut selected = Vec::new();
        let mut seen = HashSet::new();
        let mut unresolved = Vec::new();
        let mut warnings = Vec::new();

        for mention in self.0 {
            match mention {
                SkillMention::Path { name, path, required } => {
                    if select_by_path(&catalog, CanonicalSkillPath::new(&path), &mut seen, &mut selected) {
                        continue;
                    }
                    let label = name.map_or_else(|| "Skill link".to_string(), |name| format!("Selected skill `{name}`"));
                    let reason = if complete {
                        "is unavailable, disabled, or ambiguous"
                    } else {
                        "could not be resolved in the incomplete skill catalog"
                    };
                    let warning = format!("{label} at {path} {reason}");
                    if required {
                        unresolved.push(warning);
                    } else {
                        warnings.push(warning);
                    }
                }
                SkillMention::Plain(name) => {
                    let mut matches = catalog.entries.iter().filter(|entry| entry.entry.name == name);
                    let first = matches.next();
                    if matches.next().is_some() {
                        warnings.push(format!("Skill name `{name}` is ambiguous; use an exact skill path."));
                    } else if !complete {
                        warnings.push(format!("Could not resolve `${name}` as a skill: discovery is incomplete. Use an exact skill path."));
                    } else if let Some(entry) = first {
                        push_selected(entry.entry, &mut seen, &mut selected);
                    } else {
                        // Plain dollar mentions are shared with other capability owners.
                        // A missing skill must not reject a valid non-skill mention.
                        warnings.push(format!("No available skill matched `${name}`."));
                    }
                }
            }
        }
        if unresolved.is_empty() {
            Ok((selected, warnings))
        } else {
            Err(unresolved)
        }
    }
}

fn select_by_path(
    catalog: &CanonicalSkillCatalog<'_>,
    path: CanonicalSkillPath<'_>,
    seen: &mut HashSet<SkillCatalogEntryKey>,
    selected: &mut Vec<SkillCatalogEntry>,
) -> bool {
    let mut matches = catalog.entries.iter().filter(|entry| {
        if let Some(locator) = entry.entry.main_prompt.host_catalog_locator()
            && locator == path.0
        {
            return true;
        }
        // Count aliases and exact matches together. Preferring native spelling
        // before checking aliases could hide a different enabled owner.
        entry.matches(path) || entry.matches_native_alias(path)
    });
    if let Some(entry) = matches.next() {
        if matches.next().is_some() {
            return false;
        }
        push_selected(entry.entry, seen, selected);
        return true;
    }
    false
}

fn push_selected(
    entry: &SkillCatalogEntry,
    seen: &mut HashSet<SkillCatalogEntryKey>,
    selected: &mut Vec<SkillCatalogEntry>,
) {
    let key = SkillCatalogEntryKey::from(entry);
    if seen.insert(key) {
        selected.push(entry.clone());
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CanonicalSkillPath<'a>(&'a str);

impl<'a> CanonicalSkillPath<'a> {
    fn new(path: &'a str) -> Self {
        Self(normalize_skill_path(path))
    }
}

struct CanonicalSkillCatalog<'a> {
    entries: Vec<CanonicalSkillCatalogEntry<'a>>,
}

impl<'a> CanonicalSkillCatalog<'a> {
    fn new(catalog: &'a SharedSkillCatalog) -> Self {
        Self {
            entries: catalog
                .entries
                .iter()
                .filter(|entry| entry.enabled)
                .map(CanonicalSkillCatalogEntry::new)
                .collect(),
        }
    }
}

struct CanonicalSkillCatalogEntry<'a> {
    entry: &'a SkillCatalogEntry,
    main_prompt: CanonicalSkillPath<'a>,
    id: CanonicalSkillPath<'a>,
    display_path: Option<CanonicalSkillPath<'a>>,
    selection_paths: Vec<CanonicalSkillPath<'a>>,
}

impl<'a> CanonicalSkillCatalogEntry<'a> {
    fn new(entry: &'a SkillCatalogEntry) -> Self {
        Self {
            entry,
            main_prompt: CanonicalSkillPath::new(entry.main_prompt.as_str()),
            id: CanonicalSkillPath::new(&entry.id.0),
            display_path: entry.display_path.as_deref().map(CanonicalSkillPath::new),
            selection_paths: entry
                .selection_paths
                .iter()
                .map(|path| CanonicalSkillPath::new(path))
                .collect(),
        }
    }

    fn matches_native_alias(&self, path: CanonicalSkillPath<'_>) -> bool {
        #[cfg(windows)]
        {
            self.entry.authority.kind == crate::catalog::SkillSourceKind::Host
                && std::iter::once(self.main_prompt)
                    .chain(self.selection_paths.iter().copied())
                    .any(|candidate| host_skill_paths_match(candidate.0, path.0))
        }
        #[cfg(not(windows))]
        {
            let _ = path;
            false
        }
    }

    fn matches(&self, path: CanonicalSkillPath<'_>) -> bool {
        self.main_prompt.0 == path.0
            || self.id.0 == path.0
            || self
                .display_path
                .is_some_and(|candidate| {
                    candidate.0 == path.0
                        && (!cfg!(windows)
                            || self.entry.main_prompt.host_skill_index().is_none()
                            || candidate == self.main_prompt)
                })
            || self
                .selection_paths
                .iter()
                .any(|candidate| candidate.0 == path.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SkillCatalogEntryKey {
    authority: SkillAuthority,
    package: SkillPackageId,
}

impl From<&SkillCatalogEntry> for SkillCatalogEntryKey {
    fn from(entry: &SkillCatalogEntry) -> Self {
        Self {
            authority: entry.authority.clone(),
            package: entry.id.clone(),
        }
    }
}
