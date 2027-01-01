//! Bounded delivery for nested tool contracts.
//!
//! `resolve_tool(name).description` hands a contract to a script, and scripts
//! print it. Complete contracts reach about 28 KB, so printing two or three overflowed the
//! cell's display budget and cost a recovery generation. A large contract therefore renders as
//! a bounded core plus named sections, each small enough to print. Together they keep every
//! word of the complete contract; only a section-free contract is the same text as before.

use std::collections::BTreeSet;

use super::metadata::DECLARATION_HEADER;
use super::metadata::append_single_declaration;
use super::metadata::render_definition_declaration;

const ARGUMENTS_IN_SECTION: &str = "type ToolArguments = unknown; // See section(\"arguments\").\n";
const RESULT_IN_SECTION: &str = "type ToolResult = unknown; // See section(\"result\").\n";
const DETAIL_SECTIONS_HEADING: &str =
    "\n\nDetail sections: use `resolve_tool(name).section()` for the full index and `text(resolve_tool(name).section(\"<section>\"))` to print one. Available: ";

/// Divides the core from its sections inside the one `description` string that the host transports.
const SECTION_SEPARATOR: char = '\u{1e}';
/// Contracts up to this size stay whole: splitting them would only add a lookup.
const WHOLE_CONTRACT_BYTES: usize = 6_000;
const CORE_PROSE_BYTES: usize = 1_500;
/// A result type this short stays in the core's declaration.
const CORE_RESULT_BYTES: usize = 1_200;
/// Keeps a few sections together under a cell's default display budget.
const SECTION_BYTES: usize = 12_000;
const FULL_CORE_NOTICE: &str = "See section(\"full_core\") for the declaration and overview.";

pub(super) fn exceeds_whole_contract(bytes: usize) -> bool {
    bytes > WHOLE_CONTRACT_BYTES
}

/// A longer section is delivered in numbered parts.
pub(super) fn exceeds_section(bytes: usize) -> bool {
    bytes > SECTION_BYTES
}

/// Authored or provider text must not be able to forge a section boundary.
pub(super) fn sanitize_contract_text(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains(SECTION_SEPARATOR) {
        text.replace(SECTION_SEPARATOR, " ").into()
    } else {
        text.into()
    }
}

pub(super) fn trimmed_guidance(description: Option<&str>) -> Option<&str> {
    description.map(str::trim).filter(|text| !text.is_empty())
}

pub(crate) fn namespace_guidance(description: Option<&str>) -> Option<std::borrow::Cow<'_, str>> {
    trimmed_guidance(description).map(sanitize_contract_text)
}

pub(crate) fn strip_namespace_guidance<'a>(description: &'a str, guidance: &str) -> Option<&'a str> {
    description.strip_prefix(guidance)?.strip_prefix("\n\n")
}

/// What `.description` returns: the whole contract, or the core of a sectioned one.
pub fn contract_core(description: &str) -> &str {
    description
        .split_once(SECTION_SEPARATOR)
        .map_or(description, |(core, _)| core)
}

fn sections(description: &str) -> impl Iterator<Item = (&str, &str)> {
    description
        .split(SECTION_SEPARATOR)
        .skip(1)
        .filter_map(|section| section.split_once('\n'))
}

pub fn contract_section<'a>(description: &'a str, name: &str) -> Option<&'a str> {
    sections(description).find_map(|(key, text)| (key == name).then_some(text))
}

pub fn contract_section_names(description: &str) -> impl Iterator<Item = &str> {
    sections(description).map(|(name, _)| name)
}

/// Append to the core, leaving the sections that follow it in place.
pub fn append_to_contract_core(description: &str, note: &str) -> String {
    let core = contract_core(description);
    let note = sanitize_contract_text(note);
    if core.len().saturating_add(note.len() + 1) <= WHOLE_CONTRACT_BYTES {
        return format!("{core}\n{note}{}", &description[core.len()..]);
    }
    let mut sections = Vec::new();
    push_section(&mut sections, "contract_notice", note.into_owned());
    const NOTICE: &str = "\nSee section(\"contract_notice\") for additional runtime guidance.";
    if core.len() + NOTICE.len() <= WHOLE_CONTRACT_BYTES {
        return format!("{core}{NOTICE}{}{}", &description[core.len()..], encode_sections(sections));
    }
    // Preserve the complete original core rather than truncate any contract.
    push_section(&mut sections, "full_core", core.to_owned());
    format!("{FULL_CORE_NOTICE}{NOTICE}{}{}",
        &description[core.len()..], encode_sections(sections))
}

pub(super) struct ContractParts<'a> {
    pub tool_name: &'a str,
    pub input_name: &'a str,
    pub guidance: Option<&'a str>,
    pub prose: &'a str,
    pub result_envelope: Option<&'a str>,
    pub aliases: &'a [String],
    pub input_type: &'a str,
    pub output_type: &'a str,
    /// Authoritative schemas and focused excerpts, including admitted operation names.
    pub schemas: Vec<(&'a str, String)>,
}

pub(super) fn render_sectioned_contract(parts: ContractParts<'_>) -> String {
    let reserved = ["arguments", "result", "guidance", "details", "contract_notice", "full_core"]
        .into_iter().chain(parts.schemas.iter().map(|(label, _)| *label))
        .collect::<BTreeSet<_>>();
    let (core_prose, mut sections) = split_prose(parts.prose, &reserved);
    let mut compact_input = keep_first_comment_sentences(parts.input_type);
    let compact_output = keep_first_comment_sentences(parts.output_type);
    let compact_arguments = with_aliases(parts.aliases, keep_first_comment_sentences, &compact_input);
    let compact_result = with_aliases(parts.aliases, keep_first_comment_sentences, &compact_output);
    // Each projection includes its complete compact type after the aliases.
    let inline_input = compact_arguments.len() <= 1_500;
    let inline_result = compact_result.len() <= CORE_RESULT_BYTES;
    let full_arguments = with_aliases(parts.aliases, str::to_owned, parts.input_type);
    if !inline_input || compact_arguments != full_arguments {
        push_section(&mut sections, "arguments", full_arguments);
    }
    if !inline_input {
        compact_input = "ToolArguments".to_owned();
    }
    let full_result = with_aliases(parts.aliases, str::to_owned, parts.output_type);
    if !inline_result || compact_result != full_result {
        let envelope = parts.result_envelope.unwrap_or("");
        push_section(&mut sections, "result", format!("{envelope}{full_result}"));
    }
    for (label, schema) in parts.schemas {
        push_section(&mut sections, label, schema);
    }

    let mut core = String::new();
    if let Some(guidance) = parts.guidance {
        if guidance.len() <= 650 {
            core.push_str(guidance);
            core.push_str("\n\n");
        } else {
            push_section(&mut sections, "guidance", guidance.to_owned());
        }
    }
    core.push_str(&core_prose);
    core.push_str(DECLARATION_HEADER);
    if !inline_input {
        core.push_str(ARGUMENTS_IN_SECTION);
    }
    if !inline_result {
        core.push_str(RESULT_IN_SECTION);
    } else if let Some(envelope) = parts.result_envelope {
        core.push_str(envelope);
    }
    let core_result = if inline_result { &compact_output } else { "ToolResult" };
    for alias in aliases_used_by(parts.aliases, &[&compact_input, core_result]) {
        core.push_str(&keep_first_comment_sentences(alias));
        core.push('\n');
    }
    let declaration = render_definition_declaration(
        parts.tool_name,
        parts.input_name,
        &compact_input,
        core_result,
        &mut core,
        false,
    );
    append_single_declaration(&mut core, &declaration);
    if core.len() > WHOLE_CONTRACT_BYTES - 250 {
        push_section(&mut sections, "full_core", core);
        core = FULL_CORE_NOTICE.to_owned();
    }
    if !sections.is_empty() {
        core.push_str(DETAIL_SECTIONS_HEADING);
        for (index, (name, _)) in sections.iter().enumerate() {
            let separator = if index == 0 { "" } else { ", " };
            if core.len() + separator.len() + name.len() + 5 > WHOLE_CONTRACT_BYTES {
                core.push_str(", …");
                break;
            }
            core.push_str(separator);
            core.push_str(name);
        }
        core.push('.');
    }
    let mut core = sanitize_contract_text(&core).into_owned();
    append_sections(&mut core, sections);
    core
}

fn encode_sections(sections: Vec<(String, String)>) -> String {
    let mut encoded = String::new();
    append_sections(&mut encoded, sections);
    encoded
}

fn append_sections(output: &mut String, sections: Vec<(String, String)>) {
    for (name, text) in sections {
        output.push(SECTION_SEPARATOR);
        output.push_str(&name);
        output.push('\n');
        output.push_str(&sanitize_contract_text(&text));
    }
}

/// A sentence ends at a period before a space, past common abbreviations.
pub fn first_sentence(text: &str) -> &str {
    let mut search_from = 0;
    while let Some(offset) = text[search_from..].find(". ") {
        let end = search_from + offset + 1;
        let word = text[..end - 1]
            .rsplit(char::is_whitespace)
            .next()
            .unwrap_or("");
        if !matches!(word, "e.g" | "i.e" | "vs" | "etc") {
            return &text[..end];
        }
        search_from = end;
    }
    text
}

fn keep_first_comment_sentences(rendered: &str) -> String {
    let mut kept = String::with_capacity(rendered.len());
    for (index, line) in rendered.split('\n').enumerate() {
        if index > 0 {
            kept.push('\n');
        }
        let comment = line.trim_start();
        if comment.starts_with("// ") {
            kept.push_str(&line[..line.len() - comment.len()]);
            kept.push_str(first_sentence(comment));
        } else {
            kept.push_str(line);
        }
    }
    kept
}

fn with_aliases(aliases: &[String], project: impl Fn(&str) -> String, rendered: &str) -> String {
    let mut text = String::new();
    for alias in aliases_used_by(aliases, &[rendered]) {
        text.push_str(&project(alias));
        text.push('\n');
    }
    text.push_str(rendered);
    text
}

fn is_identifier_char(character: char) -> bool {
    character == '_' || character == '$' || character.is_ascii_alphanumeric()
}

fn mentions_identifier(text: &str, name: &str) -> bool {
    text.match_indices(name).any(|(at, _)| {
        !text[..at].chars().next_back().is_some_and(is_identifier_char)
            && !text[at + name.len()..]
                .chars()
                .next()
                .is_some_and(is_identifier_char)
    })
}

/// Aliases reference one another, so follow them from the text that stays.
fn aliases_used_by<'a>(aliases: &'a [String], roots: &[&str]) -> Vec<&'a str> {
    let names = aliases
        .iter()
        .map(|alias| {
            alias
                .strip_prefix("type ")
                .and_then(|rest| rest.split_once(" ="))
                .map(|(name, _)| name)
        })
        .collect::<Vec<_>>();
    let mut used = vec![false; aliases.len()];
    let mut frontier = roots.to_vec();
    while let Some(text) = frontier.pop() {
        for (index, name) in names.iter().enumerate() {
            if !used[index] && name.is_some_and(|name| mentions_identifier(text, name)) {
                used[index] = true;
                frontier.push(&aliases[index]);
            }
        }
    }
    aliases
        .iter()
        .zip(used)
        .filter_map(|(alias, used)| used.then_some(alias.as_str()))
        .collect()
}

/// Top-level names across union branches, so a script knows what it can read without
/// fetching the whole type.
fn paragraphs(prose: &str) -> Vec<String> {
    let mut paragraphs = Vec::new();
    let mut current = String::new();
    let mut fenced = false;
    for line in prose.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        }
        if line.trim().is_empty() && !fenced {
            if !current.is_empty() {
                paragraphs.push(std::mem::take(&mut current));
            }
            continue;
        }
        if !current.is_empty() {
            current.push('\n');
        }
        current.push_str(line);
    }
    if !current.is_empty() {
        paragraphs.push(current);
    }
    paragraphs
}

fn append_paragraph(text: &mut String, paragraph: &str) {
    if !text.is_empty() {
        text.push_str("\n\n");
    }
    text.push_str(paragraph);
}

/// The head names a section only when it reads as a label, such as `Search guidance:`.
fn section_title(paragraph: &str) -> Option<String> {
    let line = paragraph.lines().next()?;
    let end = line.find([':', '('])?;
    let head = line[..end].trim();
    if head.is_empty() || head.len() > 48 || head.contains(['.', ',']) {
        return None;
    }
    if head.split_whitespace().count() > 5 {
        return None;
    }
    let slug = head
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect::<String>();
    Some(slug)
}

/// Split at the last sentence end within `limit`, or at the limit in sentence-free text.
fn split_at_sentence(text: &str, limit: usize) -> (&str, &str) {
    let mut end = 0;
    loop {
        let sentence = first_sentence(&text[end..]);
        let next = end + sentence.len();
        if next > limit || next == text.len() {
            break;
        }
        end = next;
    }
    if end == 0 {
        end = text.floor_char_boundary(limit);
    }
    text.split_at(end)
}

fn split_prose(prose: &str, reserved: &BTreeSet<&str>) -> (String, Vec<(String, String)>) {
    let mut core = String::new();
    let mut details = String::new();
    let mut titled = Vec::new();
    let is_label = |paragraph: &str| {
        !paragraph.contains('\n') && paragraph.trim_end().ends_with(':')
            && section_title(paragraph).is_some()
    };
    let mut paragraphs = paragraphs(prose).into_iter().peekable();
    while let Some(mut paragraph) = paragraphs.next() {
        let has_body = is_label(&paragraph) && paragraphs.peek().is_some_and(|next| !is_label(next));
        if has_body && let Some(body) = paragraphs.next() {
            append_paragraph(&mut paragraph, &body);
            // A labeled introduction can be followed by a separate list paragraph.
            // Keep those rules with the heading instead of stranding them in details.
            while let Some(list) = paragraphs.next_if(|part| part.starts_with("- ")) {
                append_paragraph(&mut paragraph, &list);
            }
        }
        if core.len() + paragraph.len() + 2 <= CORE_PROSE_BYTES {
            append_paragraph(&mut core, &paragraph);
        } else if core.is_empty() && !has_body {
            let (head, tail) = split_at_sentence(&paragraph, CORE_PROSE_BYTES);
            core.push_str(head.trim_end());
            append_paragraph(&mut details, tail.trim_start());
        } else if let Some(title) = section_title(&paragraph) {
            titled.push((title, paragraph));
        } else {
            append_paragraph(&mut details, &paragraph);
        }
    }
    let mut sections = Vec::new();
    if !details.is_empty() {
        push_section(&mut sections, "details", details);
    }
    for (title, paragraph) in titled {
        let collides = |title: &str| reserved.iter().any(|name| {
            title == *name || title.strip_prefix(name).and_then(|suffix| suffix.strip_prefix('_'))
                .is_some_and(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        });
        let title = if collides(&title) { format!("prose_{title}") } else { title };
        push_section(&mut sections, &title, paragraph);
    }
    (core, sections)
}

fn push_section(sections: &mut Vec<(String, String)>, name: &str, text: String) {
    let mut part = 1;
    let mut push = |body: String| {
        let mut label = if part == 1 {
            name.to_owned()
        } else {
            format!("{name}_{part}")
        };
        while sections.iter().any(|(existing, _)| *existing == label) {
            part += 1;
            label = format!("{name}_{part}");
        }
        sections.push((label, body));
        part += 1;
    };
    if text.len() <= SECTION_BYTES {
        if !text.is_empty() {
            push(text);
        }
        return;
    }
    let mut rest = text.as_str();
    while !rest.is_empty() {
        let (head, tail) = if rest.len() <= SECTION_BYTES {
            (rest, "")
        } else {
            let window = &rest[..rest.floor_char_boundary(SECTION_BYTES)];
            // Prefer whole lines; minified JSON has none, so split it between members.
            let cut = window
                .rfind('\n')
                .map(|at| at + 1)
                .filter(|cut| *cut > SECTION_BYTES / 2)
                .or_else(|| window.rfind(',').map(|at| at + 1))
                .unwrap_or(window.len());
            rest.split_at(cut)
        };
        push(head.to_owned());
        rest = tail;
    }
}
