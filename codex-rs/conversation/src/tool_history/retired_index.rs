//! Owns the short index a trim leaves in place of the outputs it retired.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use codex_protocol::models::ResponseItem;

use super::ToolHistoryState;
use super::canonical_textual_output_identity;
use super::checkpoint_pins::tool_argument_text;
use super::item_call_id;
use super::phase_checkpoint_ids;

pub(super) const RETIRED_OUTPUT_HELP: &str = "Older tool outputs are now pins. read_tool_output with a pin's artifact_id returns the exact text; read_file path=context:resume-state with resume_filter.call_id returns a retired script.";
const RETIRED_SOURCE_HEADING: &str = "Files read in retired outputs, newest first (path @hash, lines shown). Check the hash before relying on old source:";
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
    lines: BTreeSet<u32>,
}

impl ShownFile {
    fn render(&self) -> String {
        let mut spans = Vec::<(u32, u32)>::new();
        for &line in &self.lines {
            match spans.last_mut() {
                Some((_, end)) if *end + 1 == line => *end = line,
                _ => spans.push((line, line)),
            }
        }
        let mut text = format!("{} @{}", self.path, self.hash);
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
        let files = self.retired_files(items, &retired);
        let mut text = RETIRED_OUTPUT_HELP.to_owned();
        if !files.is_empty() {
            text.push('\n');
            text.push_str(RETIRED_SOURCE_HEADING);
            for file in files.iter().take(MAX_FILES) {
                text.push('\n');
                text.push_str(&file.render());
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
        let mut files = Vec::<ShownFile>::new();
        let mut by_path = BTreeMap::<String, usize>::new();
        let mut note = |path: &str, hash: &str, lines: BTreeSet<u32>| {
            if let Some(&position) = by_path.get(path) {
                // Lines of an older version would misdescribe the newest one.
                if files[position].hash == hash {
                    files[position].lines.extend(lines);
                }
                return;
            }
            by_path.insert(path.to_owned(), files.len());
            files.push(ShownFile { path: path.to_owned(), hash: hash.to_owned(), lines });
        };
        let outputs = items.iter().rev().filter_map(canonical_textual_output_identity)
            .filter(|(call_id, _)| retired.contains(call_id)).collect::<Vec<_>>();
        for (_, output) in &outputs {
            // Within one output the later text is the newer one.
            for file in shown_files(output).into_iter().rev() {
                note(&file.path, &file.hash, file.lines);
            }
        }
        let shown = files.iter().map(|file| file.hash.clone()).collect::<BTreeSet<_>>();
        // A cell can read a file and show only what it made of it.
        for (call_id, _) in &outputs {
            for nested in self.code_mode_nested_evidence.get(*call_id).into_iter().flat_map(BTreeMap::values) {
                let Ok(read) = serde_json::from_str::<serde_json::Value>(&nested.output) else { continue };
                let Some(path) = read["path"].as_str().filter(|path| path.len() <= MAX_PATH_BYTES) else { continue };
                let Some(hash) = read["source_sha256"].as_str().and_then(|hash| hash.get(..HASH_CHARS)) else { continue };
                if shown.contains(hash) || files.iter().any(|file| file.path == path) {
                    continue;
                }
                files.push(ShownFile { path: path.to_owned(), hash: hash.to_owned(), lines: BTreeSet::new() });
            }
            if files.len() > MAX_FILES {
                break;
            }
        }
        files
    }
}

/// Files a Code Mode source view printed: a `path @hash` heading, then lines
/// that start with their number.
fn shown_files(output: &str) -> Vec<ShownFile> {
    let mut files = Vec::<ShownFile>::new();
    let mut in_file = false;
    for line in output.lines() {
        if let Some((path, hash)) = source_heading(line) {
            files.push(ShownFile { path: path.to_owned(), hash: hash.to_owned(), lines: BTreeSet::new() });
            in_file = true;
        } else if in_file {
            let digits = line.bytes().take_while(u8::is_ascii_digit).count();
            if digits > 0
                && line.as_bytes().get(digits).is_none_or(|next| *next == b' ')
                && let Ok(number) = line[..digits].parse()
                && let Some(file) = files.last_mut()
            {
                file.lines.insert(number);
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
fn stored_keys(items: &[ResponseItem], retired: &BTreeSet<&str>) -> Vec<String> {
    let mut keys = Vec::<String>::new();
    let mut deleting = Vec::<&str>::new();
    for item in items.iter().rev() {
        let Some(script) = tool_argument_text(item) else { continue };
        if item_call_id(item).is_some_and(|call_id| retired.contains(call_id)) {
            for key in literal_store_keys(script) {
                let quoted = [format!("\"{key}\""), format!("'{key}'")];
                if keys.len() <= MAX_STORED_KEYS
                    && !keys.iter().any(|known| known == key)
                    && !deleting.iter().any(|script| quoted.iter().any(|name| script.contains(name.as_str())))
                {
                    keys.push(key.to_owned());
                }
            }
        }
        if script.contains("deleteStored(") {
            deleting.push(script);
        }
    }
    keys
}

fn literal_store_keys(script: &str) -> impl Iterator<Item = &str> {
    script.match_indices("store(").filter_map(|(start, call)| {
        let before = script[..start].bytes().next_back();
        if before.is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$' | b'.')) {
            return None;
        }
        let rest = &script[start + call.len()..];
        let quote = rest.chars().next().filter(|quote| matches!(quote, '"' | '\''))?;
        let (key, after) = rest[1..].split_once(quote)?;
        let plain = key.bytes().all(|byte| byte.is_ascii_graphic() || byte == b' ');
        (!key.is_empty() && key.len() <= MAX_KEY_BYTES && plain && after.trim_start().starts_with(','))
            .then_some(key)
    })
}
