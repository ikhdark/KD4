//! Owns measuring how much of what the last trim retired was shown again.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;

use codex_protocol::models::ResponseItem;

use super::canonical_textual_output_identity;
use super::phase_checkpoint_ids;

/// Shorter lines repeat by chance.
const MINIMUM_LINE_BYTES: usize = 24;

/// Share of the text the newest checkpoint retired that later outputs showed
/// again, by distinct lines. `None` when that was not measured: without a
/// checkpoint, without any output since, or after a summary took the retired
/// outputs out of the history.
pub fn returned_output_share(items: &[ResponseItem]) -> Option<f64> {
    let (position, retired) = items.iter().enumerate().rev().find_map(|(position, item)| {
        phase_checkpoint_ids(item).filter(|ids| !ids.is_empty()).map(|ids| (position, ids))
    })?;
    let mut retired = retired.into_iter().collect::<HashSet<_>>();
    let mut later = items[position..].iter().filter_map(canonical_textual_output_identity).peekable();
    later.peek()?;
    let mut lines = HashMap::<u64, usize>::new();
    for (call_id, output) in items[..position].iter().filter_map(canonical_textual_output_identity) {
        if retired.remove(call_id) {
            lines.extend(comparable_lines(&output));
        }
    }
    if !retired.is_empty() {
        return None;
    }
    let total = lines.values().sum::<usize>();
    let mut returned = 0usize;
    for (_, output) in later {
        for (line, _) in comparable_lines(&output) {
            returned += lines.remove(&line).unwrap_or(0);
        }
    }
    (total > 0).then(|| returned as f64 / total as f64)
}

/// Lines without their indentation and line number, as (hash, size).
fn comparable_lines(output: &str) -> impl Iterator<Item = (u64, usize)> {
    output.lines().filter_map(|line| {
        let line = line.trim();
        let line = line.trim_start_matches(|character: char| character.is_ascii_digit()).trim_start();
        (line.len() >= MINIMUM_LINE_BYTES).then(|| {
            let mut hasher = DefaultHasher::new();
            line.hash(&mut hasher);
            (hasher.finish(), line.len())
        })
    })
}
