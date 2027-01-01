//! Owns measuring how much of what each trim retired was shown again.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;

use codex_protocol::models::ResponseItem;

use super::canonical_textual_output_identity;
use super::phase_checkpoint::phase_checkpoint_payload;

/// Shorter lines repeat by chance.
const MINIMUM_LINE_BYTES: usize = 24;

/// Of the text that one trim retired, the share that later outputs showed again.
#[derive(Clone, Debug, PartialEq)]
pub struct ReturnedOutput {
    /// The retirement attempt that recorded the checkpoint.
    pub event_id: String,
    pub share: f64,
}

#[derive(Default)]
struct Trim {
    event_id: String,
    retired: usize,
    returned: usize,
    /// Without any output since, nothing was measured.
    followed: bool,
}

/// The share of every trim whose checkpoint is in the history, by distinct lines and
/// oldest first. Text can return after a later trim too, so each one is measured to
/// the end. A summary takes the checkpoints and the retired outputs out together.
pub fn returned_outputs(items: &[ResponseItem]) -> Vec<ReturnedOutput> {
    let mut trims = Vec::<Trim>::new();
    let mut outputs = HashMap::new();
    // The lines that have not returned yet, with their size and the trim that retired them.
    let mut missing = HashMap::<u64, (usize, usize)>::new();
    for item in items {
        if let Some((call_id, output)) = canonical_textual_output_identity(item) {
            if !trims.is_empty() {
                for (line, _) in comparable_lines(&output) {
                    if let Some((size, trim)) = missing.remove(&line) {
                        trims[trim].returned += size;
                    }
                }
                trims.iter_mut().for_each(|trim| trim.followed = true);
            }
            outputs.insert(call_id, output);
            continue;
        }
        let Some(checkpoint) = phase_checkpoint_payload(item) else { continue };
        let Some(event_id) = checkpoint["lifecycle"]["event_id"].as_str() else { continue };
        let retired = checkpoint["receipts"].as_object().into_iter().flatten()
            .map(|(call_id, _)| outputs.remove(call_id.as_str()))
            .collect::<Option<Vec<_>>>();
        // What is not in the history cannot be compared.
        let Some(retired) = retired.filter(|retired| !retired.is_empty()) else { continue };
        let mut trim = Trim { event_id: event_id.to_owned(), ..Default::default() };
        for output in retired {
            for (line, size) in comparable_lines(&output) {
                let earlier = missing.insert(line, (size, trims.len()));
                if earlier.is_none_or(|(_, owner)| owner != trims.len()) {
                    trim.retired += size;
                }
            }
        }
        trims.push(trim);
    }
    trims.into_iter().filter(|trim| trim.followed && trim.retired > 0).map(|trim| ReturnedOutput {
        event_id: trim.event_id,
        share: trim.returned as f64 / trim.retired as f64,
    }).collect()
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
