//! Owns mapping lines of a captured working file to the lines of its committed version.

use std::ops::Range;

use serde::Serialize;
use similar::Algorithm;
use similar::DiffOp;
use similar::capture_diff_slices_deadline;

const DIFF_TIME: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Clone, Copy, Serialize)]
pub struct LineRange {
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SegmentKind {
    Unchanged,
    /// Uncommitted lines that replace the `committed` lines.
    Edited,
    /// Uncommitted lines that replace nothing and were not found elsewhere.
    Added,
    /// Committed lines that the working tree removed inside or beside the range.
    Removed,
    /// Uncommitted here, but the same text exists at the commit in `committed_path`.
    MovedOrCopied,
}

impl SegmentKind {
    pub const ALL: [Self; 5] = [
        Self::Unchanged,
        Self::Edited,
        Self::Added,
        Self::Removed,
        Self::MovedOrCopied,
    ];
}

#[derive(Serialize)]
pub struct LineSegment {
    pub kind: SegmentKind,
    /// Requested lines; absent for removed lines.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines: Option<LineRange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub committed_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub committed: Option<LineRange>,
}

/// The numbered text of one path and how it differs from the commit.
pub(crate) struct FileLines {
    /// The working text, or the committed text of a file deleted in the working tree.
    text: Vec<u8>,
    ops: Vec<DiffOp>,
    deleted: bool,
}

/// Lines without their endings, so that a line-ending conversion is not an edit.
pub(super) fn split_lines(text: &[u8]) -> Vec<&[u8]> {
    let mut lines = text
        .split(|byte| *byte == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .collect::<Vec<_>>();
    if text.is_empty() || text.ends_with(b"\n") {
        lines.pop();
    }
    lines
}

/// One-based inclusive lines of a zero-based half-open range; None when it is empty.
pub(super) fn one_based(range: Range<usize>) -> Option<LineRange> {
    (!range.is_empty()).then_some(LineRange { start: range.start + 1, end: range.end })
}

impl FileLines {
    pub(super) fn deleted_file(text: Vec<u8>) -> Self {
        let len = split_lines(&text).len();
        let ops = vec![DiffOp::Equal { old_index: 0, new_index: 0, len }];
        Self { text, ops, deleted: true }
    }

    pub(crate) fn working(committed: Option<Vec<u8>>, text: Vec<u8>) -> Self {
        let committed = committed.unwrap_or_default();
        let ops = capture_diff_slices_deadline(
            Algorithm::Myers,
            &split_lines(&committed),
            &split_lines(&text),
            Some(std::time::Instant::now() + DIFF_TIME),
        );
        Self { text, ops, deleted: false }
    }

    pub(crate) fn line_count(&self) -> usize {
        self.lines().len()
    }

    pub(super) fn lines(&self) -> Vec<&[u8]> {
        split_lines(&self.text)
    }

    pub(super) fn deleted(&self) -> bool {
        self.deleted
    }

    /// What each part of the one-based inclusive range was at the commit.
    pub(crate) fn segments(&self, path: &str, start: usize, end: usize) -> Vec<LineSegment> {
        let (first, past) = (start - 1, end);
        let mut segments = Vec::new();
        for op in &self.ops {
            let (old, new) = (op.old_range(), op.new_range());
            let overlap = new.start.max(first)..new.end.min(past);
            let (kind, lines, committed) = match op {
                DiffOp::Delete { .. } if (first..=past).contains(&new.start) => {
                    (SegmentKind::Removed, None, old)
                }
                _ if overlap.is_empty() => continue,
                DiffOp::Equal { .. } => {
                    let skipped = overlap.start - new.start;
                    let committed = old.start + skipped..old.start + skipped + overlap.len();
                    (SegmentKind::Unchanged, one_based(overlap), committed)
                }
                // Which new line replaced which old line is unknown inside one replacement.
                DiffOp::Replace { .. } => (SegmentKind::Edited, one_based(overlap), old),
                DiffOp::Insert { .. } => (SegmentKind::Added, one_based(overlap), 0..0),
                DiffOp::Delete { .. } => continue,
            };
            let committed = one_based(committed);
            segments.push(LineSegment {
                kind,
                lines,
                committed_path: committed.as_ref().map(|_| path.to_string()),
                committed,
            });
        }
        segments
    }
}
