//! Prepared and committed changes have separate lifetimes. Only published edits
//! advance the audit, authority and validation clocks.
pub(super) mod history;
mod preflight;

use std::collections::HashMap;
use std::ops::Range;
use std::time::Duration;

use codex_apply_patch::AppliedPatchFileChange;

use super::TrackedPath;
use super::TurnDiffTracker;

#[derive(Default)]
pub(super) struct EditAudit {
    files: HashMap<TrackedPath, FileEdits>,
    pending: Vec<(TrackedPath, String)>,
    failure_through: u64,
    saw_repeat: bool,
    saw_other: bool,
}

#[derive(Default)]
struct FileEdits {
    first: u64,
    last: u64,
    writes: usize,
    first_lines: Vec<Range<usize>>,
    advised: bool,
}

impl FileEdits {
    // Compare the first postimage to the second preimage, never two
    // unrelated coordinate systems. After that the file count suffices.
    fn record(
        &mut self,
        operation: u64,
        failure_through: u64,
        changes: impl Iterator<Item = (Range<usize>, Range<usize>)>,
    ) -> Option<String> {
        if self.last == operation {
            // Multiple sections in a publication are one write, but their
            // intermediate line numbers are not the final postimage.
            self.first_lines.clear();
            return None;
        }
        let previous = self.last;
        self.last = operation;
        self.writes += 1;
        if self.writes == 1 {
            self.first = operation;
            self.first_lines = changes.map(|(_, new)| new).take(128).collect();
            return None;
        }
        // A new failure makes the next edit a potential correction,
        // not a reason to erase the file's entire history.
        if previous <= failure_through {
            self.first_lines.clear();
            return None;
        }
        if self.advised {
            return None;
        }
        let reason = if self.writes == 2 {
            let prior = std::mem::take(&mut self.first_lines);
            let line = changes.filter_map(|(old, _)| {
                prior.iter().find_map(|new| {
                    let start = old.start.max(new.start);
                    (start < old.end.min(new.end)).then_some(start + 1)
                })
            }).next()?;
            format!("operations {} and {operation} overlap at pre-edit line {line}", self.first)
        } else {
            format!(
                "{} writes (first operation {}, latest {previous} and {operation})",
                self.writes, self.first
            )
        };
        self.advised = true;
        Some(reason)
    }
}

impl EditAudit {
    pub(super) fn observe(
        &mut self,
        operation: u64,
        paths: &[TrackedPath],
        change: &AppliedPatchFileChange,
        continuous: bool,
    ) {
        let (old, new) = match change {
            AppliedPatchFileChange::Update { old_content, new_content, move_path: None, .. }
                if continuous => (old_content.as_str(), new_content.as_str()),
            AppliedPatchFileChange::Add { content, overwritten_content } if continuous => {
                (overwritten_content.as_deref().unwrap_or(""), content.as_str())
            }
            // A move, deletion or unexplained preimage ends the comparison.
            _ => {
                for path in paths {
                    self.files.remove(path);
                    self.pending.retain(|(key, _)| key != path);
                }
                self.saw_other = true;
                return;
            }
        };
        if old == new {
            self.saw_other = true;
            return;
        }
        let path = &paths[0];
        let edits = self.files.entry(path.clone()).or_default();
        // Bound auxiliary work. Large changes still have exact operation counts.
        let mut spans = Vec::new();
        if edits.writes < 2 && edits.last != operation
            && (edits.writes == 0 || edits.last > self.failure_through)
            && old.len() + new.len() <= 2 * 1024 * 1024
        {
            let before = old.split_inclusive('\n').collect::<Vec<_>>();
            let after = new.split_inclusive('\n').collect::<Vec<_>>();
            let mut config = similar::TextDiff::configure();
            config.timeout(Duration::from_millis(10));
            let diff = config.diff_slices(&before, &after);
            spans.extend(diff.ops().iter()
                .filter(|op| op.tag() != similar::DiffTag::Equal)
                .take(128)
                .map(|op| (op.old_range(), op.new_range())));
        }
        let corrective = edits.last <= self.failure_through;
        if let Some(reason) = edits.record(operation, self.failure_through, spans.into_iter()) {
            if let Some((_, prior)) = self.pending.iter_mut().find(|(key, _)| key == path) {
                *prior = reason;
            } else {
                self.pending.push((path.clone(), reason));
            }
        }
        self.saw_repeat |= edits.advised && !corrective;
        self.saw_other |= !edits.advised || corrective;
    }
}

impl TurnDiffTracker {
    /// A recorded review re-arms an advisory without discarding span evidence,
    /// advancing the write clock or making a failed command count as progress.
    pub(crate) fn mark_reviewed(&mut self) {
        for edits in self.edit_audit.files.values_mut() {
            edits.advised = false;
        }
    }

    pub(crate) fn reset_edit_audit(&mut self) {
        self.edit_audit = EditAudit::default();
    }

    /// A failed command in the same batch may have preceded or followed an
    /// edit. Give corrections the benefit of the doubt in either order.
    pub(crate) fn settle_edit_audit(&mut self, fresh_failure: bool) -> bool {
        if !self.valid {
            self.reset_edit_audit();
            return false;
        }
        let repeat = std::mem::take(&mut self.edit_audit.saw_repeat);
        let other = std::mem::take(&mut self.edit_audit.saw_other);
        if fresh_failure {
            self.edit_audit.failure_through = self.next_owned_operation;
            for (path, _) in self.edit_audit.pending.drain(..) {
                if let Some(edits) = self.edit_audit.files.get_mut(&path) {
                    edits.advised = false;
                }
            }
            return false;
        }
        repeat && !other
    }

    pub(super) fn take_edit_advice(&mut self) -> Option<String> {
        let pending = std::mem::take(&mut self.edit_audit.pending);
        if pending.is_empty() || !self.valid {
            return None;
        }
        self.edit_history.warned(&pending);
        let details = pending.iter().take(4).map(|(path, reason)| {
            let name = self.display_path(path);
            let name = name.chars().take(240).collect::<String>();
            format!("{name:?}: {reason}")
        }).collect::<Vec<_>>().join("; ");
        let more = pending.len().saturating_sub(4);
        let tail = if more == 0 { String::new() } else { format!("; plus {more} more") };
        Some(format!(
            concat!(
                "Committed edit overlap or repetition: {}{}. No new command failure or instruction ",
                "change was confirmed between the latest writes. Compare the whole operation with its ",
                "intent and any new evidence. Fix the cause in one pass, remove your change, or ask the user.",
            ),
            details, tail,
        ))
    }
}
