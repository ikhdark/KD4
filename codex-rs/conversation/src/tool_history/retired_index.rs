//! Owns the short index a trim leaves in place of the outputs it retired.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;

use codex_protocol::models::ResponseItem;

use super::ToolHistoryState;
use super::canonical_textual_output_identity;
use super::checkpoint_pins::tool_argument_text;
use super::item_call_id;
use super::phase_checkpoint_ids;
use super::source_path_key;

pub(super) const RETIRED_OUTPUT_HELP: &str = concat!(
    "Retired arguments are history markers, not scripts. Do not submit them to exec. ",
    "To inspect a recorded call, use read_file with path=\"context:resume-state\", ",
    "resume_filter:{call_id:ID} and selectors:[{kind:\"json_pointer\",pointer:\"/call_arguments\"}]. ",
    "For a pinned output, read_tool_output with its artifact_id returns the exact text.",
);
const RETIRED_SOURCE_HEADING: &str = "Retired reads (path @hash, lines shown for that version). Check the hash before relying on old source:";
const SHARED_DIRECTORY: &str = "Paths below are relative to ";
const RETIRED_STORED_KEYS_HEADING: &str = "Code Mode keys that retired scripts stored: ";
const LIST_CUT: &str = "(older ones are not listed)";

/// The index costs its size on every later request, so it stays far below what
/// one repeated read of a file costs.
const MAX_FILES: usize = 32;
const MAX_RANGES_PER_FILE: usize = 6;
const MAX_STORED_KEYS: usize = 32;
const HASH_CHARS: usize = 12;
const MAX_PATH_BYTES: usize = 200;
const MAX_KEY_BYTES: usize = 48;

/// One version of a file, as retired outputs showed it.
struct ShownFile {
    path: String,
    hash: String,
    lines: Vec<u32>,
}

impl ShownFile {
    fn render(&mut self, directory: &str) -> String {
        // Most ranges never reach the bounded index. Merge only the displayed files.
        self.lines.sort_unstable();
        self.lines.dedup();
        let mut spans = Vec::<(u32, u32)>::new();
        for &line in &self.lines {
            match spans.last_mut() {
                Some((_, end)) if end.checked_add(1) == Some(line) => *end = line,
                _ => spans.push((line, line)),
            }
        }
        let mut text = format!("{} @{}", &self.path[directory.len()..], self.hash);
        for (position, (start, end)) in spans.iter().take(MAX_RANGES_PER_FILE).enumerate() {
            text.push_str(if position == 0 { " " } else { "," });
            text.push_str(&start.to_string());
            if end > start {
                text.push_str(&format!("-{end}"));
            }
        }
        if spans.len() > MAX_RANGES_PER_FILE {
            text.push_str(",...");
        }
        text
    }
}

impl ToolHistoryState {
    /// Covers the outputs earlier checkpoints retired as well: only the newest
    /// index is shown.
    pub(crate) fn retired_output_index(&self, items: &[ResponseItem], call_ids: &[String]) -> String {
        let earlier = items.iter().filter_map(phase_checkpoint_ids).flatten().collect::<Vec<_>>();
        let retired = call_ids.iter().chain(&earlier).map(String::as_str).collect::<BTreeSet<_>>();
        let mut files = self.retired_files(items, &retired);
        let mut text = RETIRED_OUTPUT_HELP.to_owned();
        if !files.is_empty() {
            text.push('\n');
            text.push_str(RETIRED_SOURCE_HEADING);
            let count = files.len().min(MAX_FILES);
            let shown = &mut files[..count];
            let directory = shared_directory(shown).to_owned();
            if !directory.is_empty() {
                text.push('\n');
                text.push_str(SHARED_DIRECTORY);
                text.push_str(&directory);
            }
            for file in shown {
                text.push('\n');
                text.push_str(&file.render(&directory));
            }
            if files.len() > MAX_FILES {
                text.push('\n');
                text.push_str(LIST_CUT);
            }
        }
        let keys = stored_keys(items, &retired);
        if !keys.is_empty() {
            text.push('\n');
            text.push_str(RETIRED_STORED_KEYS_HEADING);
            text.push_str(&keys[..keys.len().min(MAX_STORED_KEYS)].join(", "));
            if keys.len() > MAX_STORED_KEYS {
                text.push(' ');
                text.push_str(LIST_CUT);
            }
        }
        text
    }

    fn retired_files(&self, items: &[ResponseItem], retired: &BTreeSet<&str>) -> Vec<ShownFile> {
        let outputs = items.iter().rev().filter_map(canonical_textual_output_identity)
            .filter(|(call_id, _)| retired.contains(call_id)).collect::<Vec<_>>();
        // A stored row can be printed long after a newer read. Bind displays
        // to native revisions, not to the order their headers were printed in.
        let shown = outputs.iter().flat_map(|(_, output)| shown_files(output).into_iter().rev())
            .collect::<Vec<_>>();
        let mut nested = outputs.iter()
            .filter_map(|(id, _)| self.code_mode_nested_evidence.get(*id))
            .flat_map(|calls| calls.iter())
            .collect::<Vec<_>>();
        let observed = self.observation_order.iter().enumerate()
            .map(|(index, id)| (id, index)).collect::<std::collections::HashMap<_, _>>();
        nested.sort_by_cached_key(|(id, _)| std::cmp::Reverse(observed.get(id)));

        #[derive(serde::Deserialize)]
        struct ReadIdentity<'a> {
            path: String,
            source_sha256: &'a str,
        }
        let mut reads = BTreeMap::new();
        let mut versions = BTreeMap::<&str, BTreeSet<String>>::new();
        let mut order = Vec::new();
        for (_, nested) in nested {
            let Ok(read) = serde_json::from_str::<ReadIdentity>(&nested.output) else { continue };
            let Some(hash) = read.source_sha256.get(..HASH_CHARS) else { continue };
            if read.path.is_empty() || read.path.len() > MAX_PATH_BYTES {
                continue;
            }
            let key = source_path_key(Path::new(&read.path));
            if !shown.is_empty() {
                versions.entry(hash).or_default().insert(key.clone());
            }
            reads.entry(key.clone()).or_insert_with(|| {
                order.push(key);
                ShownFile { path: read.path, hash: hash.to_owned(), lines: Vec::new() }
            });
            if shown.is_empty() && order.len() > MAX_FILES {
                break;
            }
        }
        // Keep displayed files first. A relative path needs a unique match
        // for both the path suffix and revision; equal bytes alone aren't identity.
        let mut displayed = BTreeSet::new();
        let mut files = Vec::new();
        let mut aliases = BTreeMap::<String, Option<(String, String)>>::new();
        for file in shown {
            let mut key = source_path_key(Path::new(&file.path));
            if Path::new(&file.path).is_relative() && let Some(paths) = versions.get(file.hash.as_str()) {
                let mut matches = paths.iter().filter(|path| Path::new(path).ends_with(&key));
                if let Some(path) = matches.next() && matches.next().is_none() {
                    aliases.entry(key.clone()).and_modify(|owner| {
                        if owner.as_ref().is_some_and(|(known, _)| known != path) {
                            *owner = None;
                        }
                    }).or_insert_with(|| Some((path.clone(), file.path.clone())));
                    key.clone_from(path);
                }
            }
            if displayed.insert(key.clone()) {
                files.push(key.clone());
            }
            let entry = reads.entry(key).or_insert_with(|| ShownFile {
                path: file.path.clone(), hash: file.hash.clone(), lines: Vec::new(),
            });
            if entry.hash == file.hash {
                entry.lines.extend(file.lines);
            }
        }
        for (alias, owner) in aliases {
            if !displayed.contains(&alias)
                && let Some((key, path)) = owner
                && let Some(file) = reads.get_mut(&key)
            {
                file.path = path;
            }
        }
        files.extend(order.into_iter().filter(|key| !displayed.contains(key)));
        files.into_iter().filter_map(|key| reads.remove(&key)).take(MAX_FILES + 1).collect()
    }
}

fn shared_directory(files: &[ShownFile]) -> &str {
    let Some(first) = files.first() else { return "" };
    let path = first.path.as_str();
    for (end, _) in path.rmatch_indices(['/', '\\']) {
        let directory = &path[..=end];
        if directory.len() * files.len().saturating_sub(1) <= SHARED_DIRECTORY.len() + 1 {
            break;
        }
        if files.iter().all(|file| file.path.starts_with(directory)) {
            return directory;
        }
    }
    ""
}

/// Files a Code Mode source view printed: a `path @hash` heading, then lines
/// that start with their number.
fn shown_files(output: &str) -> Vec<ShownFile> {
    if memchr::memmem::find(output.as_bytes(), b" @").is_none() {
        return Vec::new();
    }
    let mut files = Vec::<ShownFile>::new();
    let mut in_file = false;
    for line in output.lines() {
        if let Some((path, hash)) = source_heading(line) {
            files.push(ShownFile { path: path.to_owned(), hash: hash.to_owned(), lines: Vec::new() });
            in_file = true;
        } else if in_file {
            let digits = line.bytes().take_while(u8::is_ascii_digit).count();
            if digits > 0
                && line.as_bytes().get(digits).is_none_or(|next| *next == b' ')
                && let Ok(number) = line[..digits].parse()
                && let Some(file) = files.last_mut()
            {
                file.lines.push(number);
            } else if !line.is_empty() && !line.starts_with("query ") && !line.starts_with("clipped ") {
                in_file = false;
            }
        }
    }
    files.retain(|file| !file.lines.is_empty());
    files
}

fn source_heading(line: &str) -> Option<(&str, &str)> {
    let (path, rest) = line.split_once(" @")?;
    let hash = rest.get(..HASH_CHARS)?;
    (!path.is_empty()
        && path.len() <= MAX_PATH_BYTES
        && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
        && rest.as_bytes().get(HASH_CHARS).is_none_or(|next| *next == b' '))
        .then_some((path, hash))
}

/// Literal keys of retired `store` calls, newest first, without those a later
/// script names while deleting. One more than is shown says that there are more.
/// A stored function shows its parameters, because its definition is retired too.
fn stored_keys(items: &[ResponseItem], retired: &BTreeSet<&str>) -> Vec<String> {
    let mut keys = Vec::<(&str, Option<String>)>::new();
    let mut deleting = Vec::<&str>::new();
    for item in items.iter().rev() {
        let Some(script) = tool_argument_text(item) else { continue };
        if item_call_id(item).is_some_and(|call_id| retired.contains(call_id)) {
            for (key, value) in literal_store_keys(script) {
                let quoted = [format!("\"{key}\""), format!("'{key}'")];
                if keys.len() <= MAX_STORED_KEYS
                    && !keys.iter().any(|(known, _)| *known == key)
                    && !deleting.iter().any(|script| quoted.iter().any(|name| script.contains(name.as_str())))
                {
                    keys.push((key, codex_tools::function_parameters(value)));
                }
            }
        }
        if script.contains("deleteStored(") {
            deleting.push(script);
        }
    }
    keys.into_iter()
        .map(|(key, parameters)| format!("{key}{}", parameters.unwrap_or_default()))
        .collect()
}

/// Each literal key with the script text of its value and everything after it.
fn literal_store_keys(script: &str) -> impl Iterator<Item = (&str, &str)> {
    script.match_indices("store(").filter_map(|(start, call)| {
        let before = script[..start].bytes().next_back();
        if before.is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$' | b'.')) {
            return None;
        }
        let rest = &script[start + call.len()..];
        let quote = rest.chars().next().filter(|quote| matches!(quote, '"' | '\''))?;
        let (key, after) = rest[1..].split_once(quote)?;
        let plain = key.bytes().all(|byte| byte.is_ascii_graphic() || byte == b' ');
        let value = after.trim_start().strip_prefix(',')?;
        (!key.is_empty() && key.len() <= MAX_KEY_BYTES && plain).then_some((key, value))
    })
}
