//! Choose one reversible representation for a successful plain exec output.
//! Owners are request-local. The thread reuses a choice, and the process a token
//! count, by digest of its exact input. No transport mutation, feature switch or canonical edit.
mod formats;
mod json_formats;
mod json_text;
mod layout_choices;
pub use layout_choices::LayoutChoices;
use codex_utils_output_truncation::OMITTED_LINES_START;
use codex_utils_output_truncation::OUTPUT_TRUNCATED_START;
use codex_utils_output_truncation::model_token_count;
use formats::{
    directory_stems, hit_sections, line_ranges, literal_backrefs, literal_windows, visible_spans,
    window_bridge,
};
use json_formats::{json_hits, numbered_json};
use layout_choices::{SelectionKey, TextDigest, text_digest};

type Owner<'a> = (&'a str, &'a str);
const MAX_OWNERS: usize = 12;
const MIN_SAVING: usize = 96;
const MAX_BYTES: usize = 64 * 1024;
// A linear gutter fold may bring an oversized listing back under MAX_BYTES.
// Never feed the extra bytes to owner searches or the other layouts.
const MAX_GUTTER_INPUT_BYTES: usize = 2 * MAX_BYTES;
/// Starts the first line of every packet; the layout number ends that line.
const LAYOUT_START: &str = "Layout ";

pub(super) struct Packet {
    pub(super) display: String,
    reuse: Reuse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reuse {
    LiteralRows,
    WholeOnly,
    /// As `WholeOnly`, but fields outside its blocks and whole text blocks are literal.
    LiteralFields,
    References,
}

impl Packet {
    pub(super) fn self_contained(&self) -> bool {
        self.reuse != Reuse::References
    }

    /// Whether a later result may still refer to this field of the original.
    pub(super) fn still_shows(&self, field: &str) -> bool {
        // A hunk merges its two sides; other fields keep their text or their JSON string.
        self.reuse == Reuse::LiteralFields
            && (self.display.contains(field)
                || serde_json::to_string(field).is_ok_and(|json| self.display.contains(&json)))
    }
}

pub(super) struct Layouts<'a> {
    literals: Vec<Literal<'a>>,
    choices: &'a LayoutChoices,
}

struct Literal<'a> {
    id: &'a str,
    text: std::borrow::Cow<'a, str>,
    digest: TextDigest,
}

impl<'a> Layouts<'a> {
    pub(super) fn new(choices: &'a LayoutChoices) -> Self {
        Self { literals: Vec::new(), choices }
    }

    pub(super) fn new_turn(&mut self) {
        self.literals.clear();
    }

    /// Called only after existing frame, exact-body, and excerpt sharing have
    /// declined. Never index hidden original rows or references to other owners.
    pub(super) fn project(
        &mut self,
        id: &'a str,
        text: &'a str,
        digest: TextDigest,
    ) -> Option<Packet> {
        if !(super::MIN_BODY_BYTES..=MAX_GUTTER_INPUT_BYTES).contains(&text.len())
            || !(1..=128).contains(&id.len())
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
            || text.starts_with(LAYOUT_START)
        {
            return None;
        }
        if text.len() > MAX_BYTES || protected(text) {
            // Only fold source line numbers, or unescape text inside a complete
            // result, which moves no field. Never register the original or
            // offer other substitutions for protected or oversized results.
            // Which layouts compete follows from the output alone, so its digest is the whole key.
            return self.choices.reuse_or_select(SelectionKey::receipts(&digest), || {
                let gutters = source_gutters_only(text);
                let json_text = text.len() <= MAX_BYTES && !incomplete_output(text);
                (gutters || json_text)
                    .then(|| select(text, Candidates::Receipts { gutters, json_text }))
                    .flatten()
            });
        }
        let literals = &self.literals;
        let key = SelectionKey::all(&digest, literals.iter().map(|owner| (owner.id, &owner.digest)));
        let packet = self.choices.reuse_or_select(key, || {
            let owners: Vec<Owner<'_>> =
                literals.iter().map(|owner| (owner.id, owner.text.as_ref())).collect();
            select(text, Candidates::All(&owners))
        });
        if packet.is_some() {
            return packet;
        }
        self.remember(id, text.into(), digest);
        None
    }

    pub(super) fn remember_visible(&mut self, id: &'a str, packet: &Packet) {
        // Coordinates include headings and refer only to the visible packet.
        if packet.reuse == Reuse::LiteralRows
            && !packet.display.contains(['⟦', '⟧'])
            && !protected(&packet.display)
        {
            self.remember(id, packet.display.clone().into(), text_digest(&packet.display));
        }
    }

    fn remember(&mut self, id: &'a str, text: std::borrow::Cow<'a, str>, digest: TextDigest) {
        if self.literals.len() == MAX_OWNERS {
            self.literals.remove(0);
        }
        self.literals.push(Literal { id, text, digest });
    }
}

// Preserve existing field/range ownership, recovery instructions, command
// diagnostics and native receipt structure even inside otherwise mixed output.
fn incomplete_output(text: &str) -> bool {
    text.contains(OUTPUT_TRUNCATED_START) || text.contains(OMITTED_LINES_START)
}

pub(super) fn preserve_loss_notice(text: &str) -> bool {
    incomplete_output(text) && !source_gutters_only(text)
}

/// A frame label is a JSON object behind `SOURCE_LABEL_START`.
const SOURCE_FRAME_START: &str = "[source {";

const PROTECTED: &[&str] = &[
    SOURCE_FRAME_START,
    "already_in_context",
    "included_content",
    "canonical_range",
    "artifact_id",
    "source_sha256",
    "remaining_requirements",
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

pub(super) fn protected(text: &str) -> bool {
    incomplete_output(text) || PROTECTED.iter().any(|marker| text.contains(marker))
}

// A receipt can share a cell with show_source. Printed whole, it is one
// unnumbered JSON line, which the gutter layout copies verbatim.
fn whole_receipt_line(line: &str) -> bool {
    line.starts_with(['{', '[']) && super::parse_lossless_json(line).is_some()
}

// Match show_source, not the similarly numbered, annotated Cargo report.
fn source_header(line: &str) -> bool {
    let Some((path, suffix)) = line.rsplit_once(" @") else {
        return false;
    };
    let (version, requested) = suffix
        .split_once(" requested as ")
        .map_or((suffix, None), |(v, p)| (v, Some(p)));
    let (hash, commit) = version
        .split_once(" commit ")
        .map_or((version, None), |(h, c)| (h, Some(c)));
    let valid_path = |p: &str| !p.is_empty() && !p.contains(['"', '{', '}']);
    valid_path(path)
        && requested.is_none_or(valid_path)
        && hash.len() == 12
        && hash.bytes().all(|b| b.is_ascii_hexdigit())
        && commit
            .is_none_or(|c| matches!(c.len(), 40 | 64) && c.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn source_query(line: &str) -> bool {
    let Some((index, notice)) = line.strip_prefix("query ").and_then(|s| s.split_once(": ")) else {
        return false;
    };
    index.parse::<usize>().is_ok()
        && (matches!(notice, "empty file" | "no matches")
            || notice
                .strip_prefix("clipped ")
                .and_then(|s| s.split_once(" to "))
                .is_some_and(|(a, b)| a.parse::<usize>().is_ok() && b.parse::<usize>().is_ok()))
}

// Only fold numbered source. Leave whole receipt lines literal and
// reject mixed frames, loss notices and recovery footers.
fn source_gutters_only(text: &str) -> bool {
    if !text.contains(" @") {
        return false;
    }
    let complete = !incomplete_output(text);
    let mut listing = None;
    let mut other_rows = 0;
    for line in text.lines() {
        if let Some((n, sep, body)) = formats::numbered_line(line.trim_start_matches('#'), false) {
            if let Some(previous) = listing
                && sep == " "
                && !line.starts_with('#')
                && n > previous
            {
                let content = body.trim_start();
                if content.starts_with(SOURCE_FRAME_START)
                    || (content.starts_with(['{', '['])
                        && protected(content)
                        && serde_json::from_str::<serde_json::Value>(content).is_ok())
                {
                    return false;
                }
                listing = Some(n);
                continue;
            }
            listing = None;
            other_rows += 1;
            if other_rows >= line_ranges::MIN_ROWS || protected(line) {
                return false;
            }
            continue;
        }
        other_rows = 0;
        if source_header(line) {
            listing = Some(0);
        } else if protected(line) {
            if !complete || !whole_receipt_line(line) {
                return false;
            }
            listing = None;
        } else if listing != Some(0) || !source_query(line) {
            listing = None;
        }
    }
    true
}

// Admission, fallback and the next append can revisit the same strings.
// Two slots per bucket keep a colliding pair of large displays from
// evicting each other on every append. Still only 4096 scalar counts.
// No text, owners, packet choices or history dependencies leave the request.
// A miss (including contention) costs a normal measurement. Never hold the
// lock while tokenizing: unrelated requests must not wait on a large output.
fn count(text: &str) -> usize {
    use sha2::{Digest, Sha256};
    use std::sync::Mutex;
    const BUCKETS: usize = 2048;
    struct Entry {
        digest: [u8; 32],
        tokens: usize,
    }
    static COUNTS: [Mutex<[Option<Entry>; 2]>; BUCKETS] =
        [const { Mutex::new([None, None]) }; BUCKETS];
    let digest: [u8; 32] = Sha256::digest(text.as_bytes()).into();
    let bucket = &COUNTS[usize::from(u16::from_le_bytes([digest[0], digest[1]])) % BUCKETS];
    let matches = |entry: &&Entry| entry.digest == digest;
    if let Ok(slots) = bucket.try_lock()
        && let Some(entry) = slots.iter().flatten().find(matches)
    {
        return entry.tokens;
    }
    let tokens = model_token_count(text);
    if let Ok(mut slots) = bucket.try_lock()
        && slots.iter().flatten().find(matches).is_none()
    {
        slots[1] = slots[0].take();
        slots[0] = Some(Entry { digest, tokens });
    }
    tokens
}

enum Candidates<'a> {
    /// Layouts that keep every receipt field where it was.
    Receipts { gutters: bool, json_text: bool },
    All(&'a [Owner<'a>]),
}

const FOLDED_SPANS: &str =
    "Expand exact output references first, then restore consecutive line prefixes.\n";

const FOLDED_HITS: &str =
    "Restore consecutive line prefixes first, then prepend the grouped search paths.\n";

const FOLDED_JSON: &str = "Restore consecutive line prefixes first, then the JSON blocks.\n";

fn select(text: &str, candidates: Candidates<'_>) -> Option<Packet> {
    let (owners, gutters, json_text) = match candidates {
        Candidates::Receipts { gutters, json_text } => (&[][..], gutters, json_text),
        Candidates::All(owners) => (owners, true, true),
    };
    // Compare complete packets including all framing. Charge the baseline
    // tokenizer only once, and only when a layout actually shrinks the bytes.
    let mut original = None;
    let mut best: Option<((usize, usize, usize), Packet)> = None;
    let mut offer = |kind: u8, body: Option<String>| {
        let Some(body) = body else { return };
        if body.len() >= text.len() {
            return;
        }
        let packet = format!("{LAYOUT_START}{kind}\n{body}");
        if packet.len() > MAX_BYTES || packet.len() >= text.len() {
            return;
        }
        let Some((base, limit, wire)) = *original.get_or_insert_with(|| {
            let json = serde_json::to_string(text).ok()?;
            Some((count(text), json.len(), count(&json)))
        }) else {
            return;
        };
        let tokens = count(&packet);
        // Later results can refer to the rows of a gutter fold, so unescaping
        // the same output must pay for losing them.
        let ceiling = best.as_ref().map_or(usize::MAX, |(score, packet)| {
            let owns_rows = matches!(kind, 12 | 13) && packet.reuse == Reuse::LiteralRows;
            score.0.saturating_sub(if owns_rows { MIN_SAVING } else { 0 })
        });
        if tokens + MIN_SAVING > base || tokens > ceiling {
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
            7 => literal_backrefs::restore(&body),
            8 => visible_spans::restore(&body, owners),
            9 => window_bridge::restore(&body, owners),
            10 => body
                .strip_prefix(FOLDED_SPANS)
                .and_then(|rows| visible_spans::restore(rows, owners))
                .and_then(|expanded| line_ranges::restore(&expanded)),
            11 => body
                .strip_prefix(FOLDED_HITS)
                .and_then(line_ranges::restore)
                .and_then(|expanded| hit_sections::restore(&expanded)),
            12 => json_text::restore(&body),
            13 => body
                .strip_prefix(FOLDED_JSON)
                .and_then(line_ranges::restore)
                .and_then(|expanded| json_text::restore(&expanded)),
            _ => None,
        };
        if decoded.as_deref() == Some(text) {
            let reuse = match kind {
                1 => Reuse::LiteralRows,
                8..=10 => Reuse::References,
                12 | 13 => Reuse::LiteralFields,
                // Combining path and gutter folds must not displace an earlier
                // row owner if the standalone winner was a search listing.
                11 if best.as_ref().is_some_and(|(_, p)| p.reuse == Reuse::LiteralRows) => {
                    Reuse::LiteralRows
                }
                _ => Reuse::WholeOnly,
            };
            best = Some((score, Packet { display: packet, reuse }))
        }
    };
    if gutters && text.contains('\n') {
        line_ranges::project(text, |packet| {
            // Any earlier visible literal (raw or folded) can own these rows.
            if let Some(folded) = packet.as_deref()
                && let Some(shared) = visible_spans::project(folded, owners)
            {
                offer(10, Some(format!("{FOLDED_SPANS}{shared}")));
            }
            offer(1, packet);
        });
    }
    let unescaped = (json_text && text.contains(['[', '{']))
        .then(|| json_text::project(text))
        .flatten();
    if gutters && let Some(unescaped) = &unescaped {
        line_ranges::project(unescaped, |rows| {
            offer(13, rows.map(|rows| format!("{FOLDED_JSON}{rows}")));
        });
    }
    offer(12, unescaped);
    if matches!(candidates, Candidates::Receipts { .. }) {
        return best.map(|(_, packet)| packet);
    }
    let paths = text.contains(['/', '\\']);
    let hits = (paths && text.contains('\n') && text.contains(':'))
        .then(|| hit_sections::project(text))
        .flatten();
    offer(2, hits.clone());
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
        offer(7, literal_backrefs::project_paths(text))
    }
    offer(7, literal_backrefs::project_ids(text));
    if !owners.is_empty() {
        offer(8, visible_spans::project(text, owners));
        if escaped || text.contains('\n') {
            offer(9, window_bridge::project(text, owners))
        }
    }
    // Compare the combined display with the best standalone layout.
    if let Some(hits) = hits {
        line_ranges::project(&hits, |rows| {
            offer(11, rows.map(|rows| format!("{FOLDED_HITS}{rows}")));
        });
    }
    best.map(|(_, packet)| packet)
}
