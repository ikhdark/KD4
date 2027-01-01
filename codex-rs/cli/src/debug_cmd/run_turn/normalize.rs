//! Replaces what differs between two runs of the same input: folders, identities, times, digests.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use regex_lite::Captures;
use regex_lite::Regex;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

/// Longest text that the document shows of one item. Digests cover all of it.
const SHOWN_TEXT_BYTES: usize = 4_000;

/// Many digests cover an identity of the run, and their text does not show which. Each one
/// is replaced by its order of appearance, so equal digests stay equal.
const DIGEST_PATTERN: &str = "[0-9a-f]{64}|[0-9a-f]{40}";

const VOLATILE_PATTERNS: [(&str, &str); 9] = [
    (r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b", "<id>"),
    (r"\b[0-9a-f]{32}\b", "<id>"),
    (r"\b\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})?", "<time>"),
    (r"<current_date>[^<]*</current_date>", "<current_date><time></current_date>"),
    (r"Wall time: [0-9.]+ (?:milli)?seconds?", "Wall time: <time>"),
    (r"\bafter [0-9.]+s\b", "after <time>"),
    (r"\bnext retry in [0-9.]+(?:ns|µs|ms|s)\b", "next retry in <time>"),
    // Process ID, start time and ordinal of one process owner.
    (r"\b\d+-\d{13}-\d+\b", "<id>"),
    // Measured JSON members, also inside JSON text that is itself a JSON string.
    (
        r#"(\\*"(?:\w*(?:_ms|_us|_ns|_seconds)|peak_working_set_bytes|(?:\w+_)?pid|process_id|session_id|chunk_id|\w*_unix\w*|\w*[a-z]At|\w*_at)\\*":\s*)(?:\\*"[0-9a-f.]+\\*"|-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)"#,
        "$1\"<volatile>\"",
    ),
];

pub(super) struct Normalizer {
    rules: Arc<Rules>,
    /// Order of appearance of each digest.
    digests: Mutex<HashMap<String, usize>>,
}

struct Rules {
    folders: Vec<(String, &'static str)>,
    volatile: Vec<(Regex, &'static str)>,
    digest: Regex,
}

impl Normalizer {
    /// Folders are matched in the given order, so an inner folder must come first.
    pub(super) fn new(folders: &[(&Path, &'static str)]) -> anyhow::Result<Self> {
        let rules = Rules {
            folders: folders
                .iter()
                .flat_map(|(folder, label)| {
                    spellings(folder).into_iter().map(move |spelling| (spelling, *label))
                })
                .collect(),
            volatile: VOLATILE_PATTERNS
                .iter()
                .map(|(pattern, label)| Ok((Regex::new(pattern)?, *label)))
                .collect::<anyhow::Result<_>>()?,
            digest: Regex::new(DIGEST_PATTERN)?,
        };
        Ok(Self { rules: Arc::new(rules), digests: Mutex::default() })
    }

    /// The same rules with an own count of digests, for one side of a comparison.
    pub(super) fn separate(&self) -> Self {
        Self { rules: Arc::clone(&self.rules), digests: Mutex::default() }
    }

    pub(super) fn text(&self, text: &str) -> String {
        let mut text = text.to_string();
        for (spelling, label) in &self.rules.folders {
            if text.contains(spelling.as_str()) {
                text = text.replace(spelling.as_str(), label);
            }
        }
        for (pattern, label) in &self.rules.volatile {
            if let std::borrow::Cow::Owned(replaced) = pattern.replace_all(&text, *label) {
                text = replaced;
            }
        }
        let mut digests = self.digests.lock().unwrap_or_else(PoisonError::into_inner);
        self.rules
            .digest
            .replace_all(&text, |found: &Captures<'_>| {
                let next = digests.len();
                format!("<digest:{}>", digests.entry(found[0].to_string()).or_insert(next))
            })
            .into_owned()
    }

    pub(super) fn value(&self, value: &Value) -> Value {
        match value {
            Value::String(text) => Value::String(self.text(text)),
            Value::Array(values) => values.iter().map(|value| self.value(value)).collect(),
            Value::Object(fields) => Value::Object(
                fields
                    .iter()
                    .map(|(name, value)| (self.text(name), self.value(value)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
}

/// How a folder appears in plain text, in JSON or JavaScript strings, and in URIs.
pub(super) fn spellings(folder: &Path) -> Vec<String> {
    let native = dunce::simplified(folder).to_string_lossy().into_owned();
    let mut spellings = vec![
        native.replace('\\', r"\\\\"),
        native.replace('\\', r"\\"),
        native.clone(),
        native.replace('\\', "/"),
    ];
    // The verbatim prefix is part of the spelling, not a second folder.
    spellings.insert(0, format!(r"\\\\?\\{}", native.replace('\\', r"\\")));
    spellings.insert(1, format!(r"\\?\{native}"));
    spellings
}

pub(super) fn digest(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// The part of a normalized text that the document shows.
pub(super) fn shown(text: &str) -> String {
    let head = &text[..text.floor_char_boundary(SHOWN_TEXT_BYTES)];
    if head.len() == text.len() {
        text.to_string()
    } else {
        format!("{head}\n[{} more bytes]", text.len() - head.len())
    }
}
