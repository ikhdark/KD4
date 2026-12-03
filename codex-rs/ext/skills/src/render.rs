use std::borrow::Cow;
use std::fmt::Write as _;

use codex_utils_string::xml_text_len;

use crate::catalog::SharedSkillCatalog;
use crate::catalog::SkillCatalogEntry;
use crate::catalog::SkillSourceKind;
use crate::fragments::AvailableSkillsInstructions;
use crate::fragments::SkillInstructions;

const MAX_AVAILABLE_SKILLS_BYTES: usize = 8_000;
pub(crate) const MAX_SELECTED_PROMPT_BYTES: usize = 32_000;
/// Source bytes a host or executor selected prompt may contribute. No budget
/// exceeds `MAX_SELECTED_PROMPT_BYTES`, so rendering never uses more. The extra
/// four bytes cover a UTF-8 sequence cut by the limit: a longer source still
/// decodes to more than the cap and is truncated exactly as the full text was.
pub(crate) const MAX_SELECTED_PROMPT_READ_BYTES: usize = MAX_SELECTED_PROMPT_BYTES + 4;
const MAX_CATALOG_SKILL_DESCRIPTION_CHARS: usize = 1_024;
const TRUNCATED_SKILL_DESCRIPTION_SUFFIX: &str = "...";

#[tracing::instrument(
    level = "trace",
    skip_all,
    fields(catalog_entry_count = catalog.entries.len())
)]
pub(crate) fn available_skills_fragment(
    catalog: &SharedSkillCatalog,
) -> Option<AvailableSkillsInstructions> {
    // Reserve space for bounded omission and recovery guidance.
    let mut total_bytes = 1_024usize;
    let mut omitted = 0usize;
    let mut skill_lines = Vec::new();

    for entry in catalog
        .entries
        .iter()
        .filter(|entry| entry.enabled && entry.prompt_visible)
    {
        let description = entry
            .short_description
            .as_deref()
            .unwrap_or(entry.description.as_str());
        let description = truncate_catalog_skill_description(description);
        let locator_kind = match &entry.authority.kind {
            SkillSourceKind::Host => "file",
            SkillSourceKind::Executor => "environment resource",
            SkillSourceKind::Orchestrator => "orchestrator resource",
            SkillSourceKind::Custom(_) => "custom resource",
        };
        let line = render_skill_line(entry, description.as_ref(), locator_kind);
        let line_bytes = line.len().saturating_add(1);
        let next_bytes = total_bytes.saturating_add(line_bytes);
        if next_bytes > MAX_AVAILABLE_SKILLS_BYTES {
            omitted = omitted.saturating_add(1);
            continue;
        }
        total_bytes = next_bytes;
        skill_lines.push(line);
    }

    let can_continue = catalog.continuation.is_some();
    if skill_lines.is_empty() && omitted == 0 && !can_continue {
        return None;
    }
    if catalog.discovery_blocked() {
        skill_lines.push("- Orchestrator skill discovery stopped on repeated pagination. Known skills remain available; use skills.list and follow next_cursor to retry incomplete discovery.".to_string());
    } else if can_continue {
        skill_lines.push("- Orchestrator skill discovery is incomplete; undiscovered skills may still be available. Continue discovery only if needed for this task.".to_string());
    } else if !catalog.is_complete() {
        skill_lines.push("- Skill discovery is incomplete. This listing does not establish absence or uniqueness; check provider availability or metadata if a needed skill is missing.".to_string());
    }
    if omitted > 0 {
        let skill_word = if omitted == 1 { "skill" } else { "skills" };
        skill_lines.push(format!(
            "- {omitted} additional {skill_word} omitted from this bounded skills list."
        ));
    }
    if can_continue
        || catalog.entries.iter().any(|entry| {
            entry.enabled
                && entry.prompt_visible
                && entry.authority.kind == SkillSourceKind::Orchestrator
        })
    {
        skill_lines.push("- Read a listed orchestrator skill directly with skills.read: use authority {\"kind\":\"orchestrator\"} and the listed locator as package; omit resource for the main instructions. For unlisted skills, use skills.list with the same authority and follow next_cursor as cursor.".to_string());
    }
    if omitted > 0
        && catalog.entries.iter().any(|entry| {
            entry.enabled && entry.prompt_visible && entry.authority.kind == SkillSourceKind::Host
        })
    {
        skill_lines.push("- For host skills, use the host skills catalog's intact skill: locators with read_file, or discover SKILL.md files under the configured skill roots with filesystem tools.".to_string());
    }
    if omitted > 0
        && catalog.entries.iter().any(|entry| {
            entry.enabled
                && entry.prompt_visible
                && entry.authority.kind == SkillSourceKind::Executor
        })
    {
        skill_lines.push("- For environment skills, discover SKILL.md files under the selected capability roots using that environment's filesystem tools; read them with read_file and its environment_id.".to_string());
    }

    Some(AvailableSkillsInstructions::from_skill_lines(skill_lines))
}

pub(crate) fn truncate_catalog_skill_description(description: &str) -> Cow<'_, str> {
    if description
        .char_indices()
        .nth(MAX_CATALOG_SKILL_DESCRIPTION_CHARS)
        .is_none()
    {
        return Cow::Borrowed(description);
    }

    let prefix_chars = MAX_CATALOG_SKILL_DESCRIPTION_CHARS
        .saturating_sub(TRUNCATED_SKILL_DESCRIPTION_SUFFIX.chars().count());
    let prefix_end = description
        .char_indices()
        .nth(prefix_chars)
        .map_or(description.len(), |(index, _)| index);
    let mut truncated = description[..prefix_end].to_string();
    truncated.push_str(TRUNCATED_SKILL_DESCRIPTION_SUFFIX);
    Cow::Owned(truncated)
}

fn render_skill_line(entry: &SkillCatalogEntry, description: &str, locator_kind: &str) -> String {
    let empty = description.is_empty();
    let name = codex_utils_string::xml_text(&entry.name);
    let description = codex_utils_string::xml_text(description);
    let path = entry.rendered_path();
    let path = codex_utils_string::xml_text(path);
    if empty {
        format!("- {name}: ({locator_kind}: {path})")
    } else {
        format!("- {name}: {description} ({locator_kind}: {path})")
    }
}

/// Water-fill the shared rendered-byte cap after every complete cost is known.
/// Small bodies keep their unused share available to large bodies, independent
/// of catalog order. Recovery envelopes remain accounted by the renderer.
pub(crate) fn selected_prompt_budgets(costs: &[usize], cap: usize) -> Vec<usize> {
    let mut order = (0..costs.len()).collect::<Vec<_>>();
    order.sort_by_key(|index| (costs[*index], *index));
    let mut budgets = vec![0; costs.len()];
    let mut remaining = cap;
    for (position, index) in order.into_iter().enumerate() {
        let budget = costs[index].min(remaining / (costs.len() - position));
        budgets[index] = budget;
        remaining -= budget;
    }
    budgets
}

/// Reserve enough space for the source-specific recovery envelope, including
/// any offset the selected-prompt cap can produce. A small complete body can
/// fit below this amount because it needs no recovery notice.
pub(crate) fn minimum_selected_prompt_bytes(entry: &SkillCatalogEntry) -> usize {
    prompt_envelope_len(entry).saturating_add(
        PromptRecovery::new(entry, 0).rendered_len(MAX_SELECTED_PROMPT_BYTES),
    )
}

pub(crate) struct PreparedSkillPrompt {
    prefix: String,
    full_escaped_bytes: usize,
    fingerprint: u64,
}

impl PreparedSkillPrompt {
    pub(crate) fn new(contents: &str, entry: &SkillCatalogEntry) -> Self {
        let full_escaped_bytes = xml_text_len(contents);
        let fingerprint = if entry.authority.kind == SkillSourceKind::Orchestrator {
            // Even a small body may be truncated by sharing the contribution budget.
            crate::tools::read::value_fingerprint(contents)
        } else {
            0
        };
        // XML escaping cannot shrink the body, so no selected fragment needs
        // source bytes beyond this valid UTF-8 prefix.
        let (prefix, _) = truncate_utf8_to_bytes(contents, MAX_SELECTED_PROMPT_BYTES);
        Self { prefix, full_escaped_bytes, fingerprint }
    }

    pub(crate) fn complete_cost(&self, entry: &SkillCatalogEntry) -> usize {
        prompt_envelope_len(entry).saturating_add(self.full_escaped_bytes)
    }
}

pub(crate) fn main_prompt_fragment(
    prompt: PreparedSkillPrompt,
    entry: &SkillCatalogEntry,
    budget: usize,
) -> Option<(SkillInstructions, bool)> {
    let fragment = |contents| SkillInstructions {
        name: entry.name.clone(),
        path: entry.main_prompt.as_str().to_string(),
        contents,
        source_scope: entry.source_scope,
    };
    let body_room = budget.checked_sub(prompt_envelope_len(entry))?;
    if prompt.full_escaped_bytes <= body_room {
        return Some((fragment(prompt.prefix), false));
    }
    let recovery = PromptRecovery::new(entry, prompt.fingerprint);
    let remaining = body_room.checked_sub(recovery.rendered_base_len)?;
    if recovery.offset_digits(0) > remaining {
        return None;
    }
    let mut escaped_len = 0usize;
    let mut end = 0usize;
    let mut utf8 = [0u8; 4];
    for ch in prompt.prefix.chars() {
        escaped_len += xml_text_len(ch.encode_utf8(&mut utf8));
        let next = end + ch.len_utf8();
        if escaped_len + recovery.offset_digits(next) > remaining {
            break;
        }
        end = next;
    }
    let mut recovered_contents = prompt.prefix;
    recovered_contents.truncate(end);
    recovery.append_to(&mut recovered_contents, end);
    Some((fragment(recovered_contents), true))
}

fn prompt_envelope_len(entry: &SkillCatalogEntry) -> usize {
    SkillInstructions::rendered_len_parts(
        &entry.name,
        entry.main_prompt.as_str(),
        &[],
        entry.source_scope,
    )
}

const RECOVERY_INTRO: &str =
    "\n\n[This skill's instructions are incomplete. The omitted portion has not been loaded. ";
// read_file's byte selectors clamp end at EOF. Use the largest exact Code Mode
// integer so snapshot and live-range reads can both continue to actual EOF.
const FILE_RECOVERY_EOF: u64 = (1 << 53) - 1;

struct PromptRecovery {
    before_offset: String,
    after_offset: Option<String>,
    rendered_base_len: usize,
}

impl PromptRecovery {
    fn new(entry: &SkillCatalogEntry, fingerprint: u64) -> Self {
        let (before_offset, after_offset) = match &entry.authority.kind {
            SkillSourceKind::Orchestrator => (
                format!(
                    "Read the remaining instructions with skills.read({{\"authority\":{{\"kind\":\"orchestrator\"}},\"package\":{},\"cursor\":\"{fingerprint:016x}:",
                    serde_json::json!(entry.id.0),
                ),
                Some("\"}); follow next_cursor as cursor until absent.".to_string()),
            ),
            SkillSourceKind::Host => match entry.main_prompt.host_catalog_locator() {
                Some(locator) => Self::file(locator, None),
                None => (
                    format!(
                        "Read the full instructions from the host file {} using filesystem tools.",
                        serde_json::json!(entry.main_prompt.as_str()),
                    ),
                    None,
                ),
            },
            SkillSourceKind::Executor => match entry.main_prompt.environment_path() {
                Some((environment_id, path)) => {
                    Self::file(&path.inferred_native_path_string(), Some(environment_id))
                }
                None => (
                    "Report that the resource has no environment binding and its instructions are unavailable.".to_string(),
                    None,
                ),
            },
            SkillSourceKind::Custom(_) => (
                "Report missing instructions; this provider exposes no model-callable recovery route.".to_string(),
                None,
            ),
        };
        let rendered_base_len = xml_text_len(RECOVERY_INTRO)
            .saturating_add(xml_text_len(&before_offset))
            .saturating_add(after_offset.as_deref().map_or(0, xml_text_len))
            .saturating_add(1); // closing bracket
        Self {
            before_offset,
            after_offset,
            rendered_base_len,
        }
    }

    fn file(path: &str, environment_id: Option<&str>) -> (String, Option<String>) {
        let mut before_offset = format!(
            "Read the remaining instructions with read_file({{\"path\":{}",
            serde_json::json!(path),
        );
        if let Some(environment_id) = environment_id {
            let _ = write!(
                before_offset,
                ",\"environment_id\":{}",
                serde_json::json!(environment_id),
            );
        }
        before_offset.push_str(",\"selectors\":[{\"kind\":\"bytes\",\"start\":");
        let after_offset = format!(
            ",\"end\":{FILE_RECOVERY_EOF}}}]}}); follow its recovery or range_recovery until the selection is complete."
        );
        (before_offset, Some(after_offset))
    }

    fn offset_digits(&self, offset: usize) -> usize {
        self.after_offset
            .as_ref()
            .map_or(0, |_| offset.max(1).ilog10() as usize + 1)
    }

    fn rendered_len(&self, offset: usize) -> usize {
        self.rendered_base_len.saturating_add(self.offset_digits(offset))
    }

    fn append_to(&self, output: &mut String, offset: usize) {
        output.push_str(RECOVERY_INTRO);
        output.push_str(&self.before_offset);
        if let Some(after_offset) = &self.after_offset {
            let _ = write!(output, "{offset}{after_offset}");
        }
        output.push(']');
    }
}

pub(crate) fn truncate_utf8_to_bytes(contents: &str, max_bytes: usize) -> (String, bool) {
    let truncated = &contents[..contents.floor_char_boundary(max_bytes)];
    (truncated.to_string(), truncated.len() < contents.len())
}
