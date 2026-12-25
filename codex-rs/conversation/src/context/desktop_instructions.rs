//! Stable projection of the known Desktop envelope. Unknown instructions stay eager.

use std::borrow::Cow;

const DESKTOP_CONTEXT_HEADING: &str = "# Codex desktop context";
const UNDISCOVERABLE_DESKTOP_TOOLS: &str =
    "These names cannot be discovered with tool_search in this inventory; report unavailable capabilities rather than searching for them.";
const DESKTOP_GUIDANCE_READ_FIRST: &str =
    "Before using any of these features, read its guidance there. Availability does not authorize actions.";

pub const LOCATOR: &str = "context:desktop";

pub(crate) const OPEN: &str = "<app-context>";
pub(crate) const CLOSE: &str = "</app-context>";
const SECTION_SEPARATOR: &str = "\n### ";

/// The callable names in the supported Desktop guidance, by section. Do not
/// infer tools from arbitrary backticked identifiers such as argument names.
fn deferred_section(section: &str) -> Option<(&str, &'static [&'static str])> {
    let heading = section.lines().next().unwrap_or_default().trim();
    let tools: &[&str] = match heading {
        "Automations" => &["automation_update", "set_thread_archived"],
        "Thread Coordination" => &[
            "create_thread",
            "fork_thread",
            "handoff_thread",
            "list_archived_threads",
            "list_threads",
            "read_thread",
            "send_message_to_thread",
            "set_thread_archived",
            "set_thread_pinned",
            "set_thread_title",
            "wait_threads",
        ],
        "Worktrees" => &["archive_worktree", "create_worktree", "restore_worktree"],
        "Sidebar Organization" => &[
            "create_sidebar_section",
            "delete_sidebar_section",
            "list_projects",
            "list_threads",
            "move_project_to_sidebar_section",
            "move_thread_to_sidebar_section",
            "rename_sidebar_section",
            "reorder_sidebar_projects",
            "reorder_sidebar_sections",
        ],
        "Pull request diff links" | "Inline Code Comments" | "Inline Artifact Follow-Ups" => &[],
        _ => return None,
    };
    Some((heading, tools))
}

/// Appended to the deferred guidance when `read_file` serves it, so only a turn
/// that reads the guidance pays for it. Include deferred tools as available too.
pub fn unavailable_tools(
    instructions: &str,
    available: &std::collections::HashSet<&str>,
) -> String {
    let Some((_, body)) = supported_body(instructions) else {
        return String::new();
    };
    let mut notes = Vec::new();
    for section in body.split(SECTION_SEPARATOR).skip(1) {
        let Some((heading, tools)) = deferred_section(section) else {
            continue;
        };
        let missing = section
            .split('`')
            .skip(1)
            .step_by(2)
            .filter(|name| tools.contains(name) && !available.contains(name))
            .collect::<std::collections::BTreeSet<_>>();
        if !missing.is_empty() {
            notes.push(format!(
                "{heading}: {}",
                missing.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
    }
    if notes.is_empty() {
        return String::new();
    }
    format!(
        "Deferred Desktop guidance references tools absent from the current inventory (including deferred tools): {}. {UNDISCOVERABLE_DESKTOP_TOOLS}",
        notes.join("; ")
    )
}

pub fn full(instructions: &str) -> Option<&str> {
    let start = instructions.find(OPEN)?;
    let end = start + instructions[start..].find(CLOSE)? + CLOSE.len();
    Some(&instructions[start..end])
}

fn supported_body(instructions: &str) -> Option<(&str, &str)> {
    let block = full(instructions)?;
    // Do not interpret arbitrary XML/Markdown as the Desktop's supported envelope.
    if instructions.matches(OPEN).count() != 1
        || instructions.matches(CLOSE).count() != 1
        || !block
            .trim_start_matches(OPEN)
            .trim_start()
            .lines()
            .next()
            .is_some_and(|line| line == DESKTOP_CONTEXT_HEADING)
        || block.contains("```")
        || block.contains("~~~")
    {
        return None;
    }
    let body = block
        .strip_prefix(OPEN)
        .unwrap_or(block)
        .strip_suffix(CLOSE)
        .unwrap_or(block);
    // The supported projection is flat H3 sections under the Desktop title.
    // Fail open at any potential H1–H3 boundary this splitter cannot preserve.
    // Setext underlines can also be thematic breaks; treating those as opaque
    // is safe and leaves the original guidance intact.
    if body
        .lines()
        .skip_while(|line| line.trim() != DESKTOP_CONTEXT_HEADING)
        .skip(1)
        .any(|line| {
            let trimmed = line.trim();
            matches!(trimmed.split_ascii_whitespace().next(), Some("#" | "##"))
                || (trimmed.split_ascii_whitespace().next() == Some("###")
                    && !line.starts_with("### "))
                || (!trimmed.is_empty()
                    && (trimmed.bytes().all(|byte| byte == b'-')
                        || trimmed.bytes().all(|byte| byte == b'=')))
        })
    {
        return None;
    }
    Some((block, body))
}

pub fn project(instructions: &str) -> Cow<'_, str> {
    let Some((block, body)) = supported_body(instructions) else {
        return Cow::Borrowed(instructions);
    };
    let mut kept = String::new();
    let mut deferred = Vec::new();
    let mut removed_bytes = 0;
    let mut sections = body.split(SECTION_SEPARATOR);
    kept.push_str(sections.next().unwrap_or_default());
    for section in sections {
        if let Some((heading, _)) = deferred_section(section) {
            removed_bytes += SECTION_SEPARATOR.len() + section.len();
            deferred.push(heading);
        } else {
            kept.push_str(SECTION_SEPARATOR);
            kept.push_str(section);
        }
    }
    if deferred.is_empty() {
        return Cow::Borrowed(instructions);
    }
    // Keep the choice independent of the request, and keep short guidance
    // eager when loading it by locator would add bytes to the prefix.
    let locator = format!(
        "\n\nAdditional Desktop guidance ({}) is retained at `read_file(path=\"{LOCATOR}\")`. {DESKTOP_GUIDANCE_READ_FIRST}\n",
        deferred.join(", ")
    );
    if locator.len() >= removed_bytes {
        return Cow::Borrowed(instructions);
    }

    kept.push_str(&locator);
    Cow::Owned(instructions.replacen(block, &format!("{OPEN}{kept}{CLOSE}"), 1))
}

/// The locator supplies the recognized feature sections of a supported
/// envelope, not another copy of its other sections. Unsupported shapes stay
/// full; short recognized sections can still be reached through the locator.
pub fn deferred(instructions: &str) -> Option<Cow<'_, str>> {
    let block = full(instructions)?;
    let Some((_, body)) = supported_body(instructions) else {
        return Some(Cow::Borrowed(block));
    };
    let mut sections = body.split(SECTION_SEPARATOR);
    let mut retained = sections.next().unwrap_or_default().to_string();
    let mut found = false;
    for section in sections.filter(|section| deferred_section(section).is_some()) {
        retained.push_str(SECTION_SEPARATOR);
        retained.push_str(section);
        found = true;
    }
    Some(if found {
        Cow::Owned(format!("{OPEN}{retained}{CLOSE}"))
    } else {
        Cow::Borrowed(block)
    })
}

