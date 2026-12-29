//! Prepared and committed changes have separate lifetimes. Only published edits
//! advance the audit, authority and validation clocks.
pub(super) mod history;
mod preflight;
pub(crate) use preflight::ProposedEndpoint;

use std::collections::HashMap;
use std::ops::Range;
use std::time::Duration;

use codex_apply_patch::AppliedPatchFileChange;

use super::TrackedPath;
use super::TurnDiffTracker;

#[derive(Default)]
pub(super) struct EditAudit {
    files: HashMap<TrackedPath, FileEdits>,
    failure_through: u64,
    saw_repeat: bool,
    saw_other: bool,
}

/// What one section of a publication adds to the audit of its file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EditSection {
    /// Another section of an operation that already counted.
    SameOperation,
    /// It changes the file again without a new failure in between.
    Repeat,
    Other,
}

#[derive(Default)]
struct FileEdits {
    first: u64,
    last: u64,
    writes: usize,
    first_lines: Vec<Range<usize>>,
}

impl FileEdits {
    // Compare the first postimage to the second preimage, never two
    // unrelated coordinate systems. After that the file count suffices.
    fn record(
        &mut self,
        operation: u64,
        failure_through: u64,
        mut changes: impl Iterator<Item = (Range<usize>, Range<usize>)>,
    ) -> EditSection {
        if self.last == operation {
            // Multiple sections in a publication are one write, but their
            // intermediate line numbers are not the final postimage.
            self.first_lines.clear();
            return EditSection::SameOperation;
        }
        let previous = self.last;
        self.last = operation;
        self.writes += 1;
        if self.writes == 1 {
            self.first = operation;
            self.first_lines = changes.map(|(_, new)| new).take(128).collect();
            return EditSection::Other;
        }
        // A new failure makes the next edit a potential correction,
        // not a reason to erase the file's entire history.
        if previous <= failure_through {
            self.first_lines.clear();
            return EditSection::Other;
        }
        let prior = std::mem::take(&mut self.first_lines);
        if self.writes > 2
            || changes.any(|(old, _)| {
                prior.iter().any(|new| old.start.max(new.start) < old.end.min(new.end))
            })
        {
            EditSection::Repeat
        } else {
            EditSection::Other
        }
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
        match edits.record(operation, self.failure_through, spans.into_iter()) {
            EditSection::SameOperation => {}
            EditSection::Repeat => self.saw_repeat = true,
            EditSection::Other => self.saw_other = true,
        }
    }
}

impl TurnDiffTracker {
    pub(crate) fn reset_edit_audit(&mut self) {
        self.edit_audit = EditAudit::default();
    }

    /// Whether the last batch only changed files again, without a new failure.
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
            return false;
        }
        repeat && !other
    }
}
