//! Owns the rule that a rebased update must land on its verified sites.

use std::collections::HashMap;

use anyhow::Context;
use codex_utils_path_uri::PathUri;

use crate::AppliedPatch;
use crate::ApplyPatchAction;
use crate::ApplyPatchFileChange;
use crate::Hunk;
use crate::UpdateFileChunk;
use crate::edit::PreparedSource;
use crate::parser;
use crate::json_edit;
use crate::seek_sequence;
use crate::unique_anchor;

/// Compute each update-chain root once in hunk order.
pub(crate) fn update_roots(previous_updates: &[Option<usize>]) -> Vec<usize> {
    let mut roots = Vec::with_capacity(previous_updates.len());
    for (index, previous) in previous_updates.iter().enumerate() {
        let root = previous.map_or(index, |previous| roots[previous]);
        roots.push(root);
    }
    roots
}

/// A verified update rebuilt against a newer source may land only where each
/// textual chunk still identifies one location. Within one snapshot, tier
/// precedence and the nearest match after an earlier chunk choose correctly;
/// across a concurrent edit they can move the approved change onto another
/// writer's copy of its lines. An unchanged result needs no check.
pub(crate) fn ensure_rebased_updates_keep_their_sites(
    hunks: &[Hunk],
    cwd: &PathUri,
    previous_updates: &[Option<usize>],
    prepared: &[Option<AppliedPatch>],
    action: &ApplyPatchAction,
) -> anyhow::Result<()> {
    // Repeated updates of one file were verified as one change under the first
    // hunk's path, ending with the last hunk's result.
    let roots = update_roots(previous_updates);
    let mut last_updates = HashMap::new();
    for (index, hunk) in hunks.iter().enumerate() {
        if matches!(hunk, Hunk::UpdateFile { .. }) {
            last_updates.insert(roots[index], index);
        }
    }
    for (index, hunk) in hunks.iter().enumerate() {
        let Hunk::UpdateFile { chunks, .. } = hunk else {
            continue;
        };
        let first = roots[index];
        let path = hunks[first].resolve_path(cwd)?;
        let verified = match action.changes().get(&path) {
            Some(ApplyPatchFileChange::Update { new_content, .. }) => Some(new_content),
            _ => None,
        };
        let current = last_updates
            .get(&first)
            .and_then(|last| prepared.get(*last)?.as_ref())
            .map(|update| &update.new_contents);
        if verified.is_some() && verified == current {
            continue;
        }
        let source = prepared
            .get(index)
            .and_then(Option::as_ref)
            .context("update was not prepared before writes")?;
        // A competing edit can remove the selected occurrence, leaving
        // only a previously weaker or later match on the new snapshot.
        // Uniqueness on just that snapshot cannot prove continuity.
        let approved = action.prepared.get(index).and_then(Option::as_ref)
            .context("verified update is missing its prepared source")?;
        if let Some(chunk) = chunk_without_unique_site(&source.original_contents, chunks)
            .or_else(|| chunk_without_unique_site(&approved.original_contents, chunks))
        {
            anyhow::bail!(
                "{}",
                site_not_unique_on_both(path.inferred_native_path_string(), chunk, index + 1)
            );
        }
    }
    Ok(())
}

fn site_not_unique_on_both(path: impl std::fmt::Display, chunk: usize, hunk: usize) -> String {
    format!("{path} changed after verification, and chunk {chunk} of hunk {hunk} does not identify exactly one location on both revisions; no files were changed. Re-read the current source and regenerate the patch.")
}

/// The 1-based ordinal of the first textual chunk whose site, its `@@` anchor
/// line followed by its old lines, `source` does not contain exactly once at
/// any match tier. Revision-bound edits are checked by their whole-file hash.
fn chunk_without_unique_site(source: &str, chunks: &[UpdateFileChunk]) -> Option<usize> {
    let source = PreparedSource::new(source);
    let (lines, _) = source.line_view(chunks);
    chunks
        .iter()
        .position(|chunk| {
            let context = chunk.change_context.as_ref();
            if json_edit::is_json_chunk(chunk)
                || unique_anchor::is_anchor_chunk(chunk)
                || context.is_some_and(|context| parser::form_arguments(context, parser::RANGE_FORM).is_some()
                || parser::form_arguments(context, parser::COUNTED_REPLACE_FORM).is_some()) {
                return false;
            }
            let site = context
                .into_iter()
                .chain(&chunk.old_lines)
                .cloned()
                .collect::<Vec<_>>();
            !site.is_empty()
                && seek_sequence::candidate_starts_at_any_tier(&lines, &site, 2).len() != 1
        })
        .map(|index| index + 1)
}
