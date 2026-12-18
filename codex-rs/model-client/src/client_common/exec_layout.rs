//! Choose one reversible representation for a successful plain exec output.
//! All state belongs to one projection of one candidate history. There is no
//! cross-request cache, transport mutation, feature switch or canonical edit.
#[path = "exec_layout/formats.rs"]
mod formats;
#[path = "exec_layout/json_formats.rs"]
mod json_formats;
use codex_utils_output_truncation::model_token_count;
use formats::{
    directory_stems, hit_sections, line_ranges, literal_windows, path_backrefs, visible_spans,
    window_bridge,
};
use json_formats::{json_hits, numbered_json};

type Owner<'a> = (&'a str, &'a str);
const MAX_OWNERS: usize = 12;
const MIN_SAVING: usize = 96;
const MAX_BYTES: usize = 64 * 1024;

#[derive(Default)]
pub(super) struct Layouts<'a> {
    literals: Vec<(&'a str, std::borrow::Cow<'a, str>)>,
}

impl<'a> Layouts<'a> {
    pub(super) fn new_turn(&mut self) {
        self.literals.clear();
    }

    /// Called only after existing frame, exact-body, and excerpt sharing have
    /// declined. Never index hidden original rows or references to other owners.
    pub(super) fn project(&mut self, id: &'a str, text: &'a str) -> Option<String> {
        if !(super::MIN_BODY_BYTES..=MAX_BYTES).contains(&text.len())
            || !(1..=128).contains(&id.len())
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
            || text.starts_with("Layout ")
            || PROTECTED.iter().any(|marker| text.contains(marker))
        {
            return None;
        }
        let owners: Vec<Owner<'_>> = self.literals.iter().map(|(k, v)| (*k, v.as_ref())).collect();
        if let Some(packet) = select(text, &owners) {
            return Some(packet);
        }
        self.remember(id, text.into());
        None
    }

    pub(super) fn remember_visible(&mut self, id: &'a str, packet: &str) {
        // Layout 1 only strips consecutive gutters. Row coordinates refer to
        // the displayed packet, counting its header, not to the source file.
        if packet.starts_with("Layout 1\n") && !packet.contains(['⟦', '⟧']) {
            self.remember(id, packet.to_owned().into());
        }
    }

    fn remember(&mut self, id: &'a str, text: std::borrow::Cow<'a, str>) {
        if self.literals.len() == MAX_OWNERS {
            self.literals.remove(0);
        }
        self.literals.push((id, text));
    }
}

// Preserve existing field/range ownership, recovery instructions, command
// diagnostics and native receipt structure even inside otherwise mixed output.
const PROTECTED: &[&str] = &[
    "[source {",
    "already_in_context",
    "included_content",
    "canonical_range",
    "artifact_id",
    "source_sha256",
    "effective_capabilities",
    "remaining_requirements",
    "pinned_requirements",
    "tool_failure",
    "nested_command_failure",
    "nested_result_recovery_directory",
    "rollout_payload_artifact",
    "\"session_id\":",
    "\"success\":false",
    "\"complete\":false",
    "\"status\":\"error\"",
    "\"exit_code\":",
    "\"recovery\":",
    "\"remaining_selectors\":",
    "\"unresolved\":",
];

// Admission, fallback and the next append can revisit the same strings.
// Keep only fixed-vocabulary scalar counts in a bounded direct-mapped table.
// No text, owners, packet choices or history dependencies leave the request.
// A miss (including contention) costs a normal measurement. Never hold the
// lock while tokenizing: unrelated requests must not wait on a large output.
fn count(text: &str) -> usize {
    use sha2::{Digest, Sha256};
    use std::sync::Mutex;
    const N: usize = 4096;
    struct Entry {
        digest: [u8; 32],
        tokens: usize,
    }
    static COUNTS: [Mutex<Option<Entry>>; N] = [const { Mutex::new(None) }; N];
    let digest: [u8; 32] = Sha256::digest(text.as_bytes()).into();
    let bucket = &COUNTS[usize::from(u16::from_le_bytes([digest[0], digest[1]])) % N];
    if let Ok(slot) = bucket.try_lock()
        && let Some(entry) = slot.as_ref()
        && entry.digest == digest
    {
        return entry.tokens;
    }
    let tokens = model_token_count(text);
    if let Ok(mut slot) = bucket.try_lock() {
        *slot = Some(Entry { digest, tokens });
    }
    tokens
}

fn select(text: &str, owners: &[Owner<'_>]) -> Option<String> {
    // Compare complete packets including all framing. Charge the baseline
    // tokenizer only once, and only when a layout actually shrinks the bytes.
    let mut original = None;
    let mut best: Option<((usize, usize, usize), String)> = None;
    let mut offer = |kind: u8, body: Option<String>| {
        let Some(body) = body else { return };
        if body.len() >= text.len() {
            return;
        }
        let packet = format!("Layout {kind}\n{body}");
        if packet.len() >= text.len() {
            return;
        }
        let Some((base, limit, wire)) = *original.get_or_insert_with(|| {
            let json = serde_json::to_string(text).ok()?;
            Some((count(text), json.len(), count(&json)))
        }) else {
            return;
        };
        let tokens = count(&packet);
        if tokens + MIN_SAVING > base || best.as_ref().is_some_and(|(score, _)| tokens > score.0) {
            return;
        }
        let Ok(json) = serde_json::to_string(&packet) else {
            return;
        };
        if json.len() > limit {
            return;
        }
        let encoded = count(&json);
        let score = (tokens, encoded, packet.len());
        if encoded >= wire || best.as_ref().is_some_and(|(prev, _)| score >= *prev) {
            return;
        }
        // Do not send a lossy candidate, even when it appears cheaper.
        let decoded = match kind {
            1 => line_ranges::restore(&body),
            2 => hit_sections::restore(&body),
            3 => literal_windows::restore(&body),
            4 => directory_stems::restore(&body),
            5 => numbered_json::restore(&body),
            6 => json_hits::restore(&body),
            7 => path_backrefs::restore(&body),
            8 => visible_spans::restore(&body, owners),
            9 => window_bridge::restore(&body, owners),
            _ => None,
        };
        if decoded.as_deref() == Some(text) {
            best = Some((score, packet))
        }
    };
    let paths = text.contains(['/', '\\']);
    if text.contains('\n') {
        line_ranges::project(text, |packet| offer(1, packet));
        if paths && text.contains(':') {
            offer(2, hit_sections::project(text))
        }
    }
    let escaped = text.contains("\\n");
    if escaped {
        offer(3, literal_windows::project(text))
    }
    if paths {
        offer(4, directory_stems::project(text))
    }
    if text.contains(['[', '{']) {
        offer(5, numbered_json::project(text));
        if escaped && paths {
            offer(6, json_hits::project(text))
        }
    }
    if paths {
        offer(7, path_backrefs::project(text))
    }
    if !owners.is_empty() {
        offer(8, visible_spans::project(text, owners));
        if escaped || text.contains('\n') {
            offer(9, window_bridge::project(text, owners))
        }
    }
    best.map(|(_, packet)| packet)
}
