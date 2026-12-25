//! Counts added or removed lines in a unified diff.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AcceptedLineCounts {
    pub(crate) accepted_added_lines: u64,
    pub(crate) accepted_deleted_lines: u64,
}

pub(crate) fn accepted_line_counts_from_unified_diff(unified_diff: &str) -> AcceptedLineCounts {
    let mut remaining = None;
    let mut accepted_added_lines = 0;
    let mut accepted_deleted_lines = 0;

    for line in unified_diff.lines() {
        if line.starts_with("diff --git ") {
            remaining = None;
        } else if let Some(header) = line.strip_prefix("@@ ") {
            remaining = unified_diff_hunk_lengths(header);
        } else if let Some((old, new)) = remaining {
            // A range is exhausted by actual hunk records, not by recognizing
            // header-shaped content such as a deletion whose text begins "--".
            remaining = match line.as_bytes().first() {
                Some(b'+') if new != 0 => {
                    accepted_added_lines += 1;
                    Some((old, new - 1))
                }
                Some(b'-') if old != 0 => {
                    accepted_deleted_lines += 1;
                    Some((old - 1, new))
                }
                Some(b' ') if old != 0 && new != 0 => Some((old - 1, new - 1)),
                Some(b'\\') => Some((old, new)), // No newline at end of file.
                _ => None,
            }
            .filter(|&(old, new)| old != 0 || new != 0);
        }
    }

    AcceptedLineCounts {
        accepted_added_lines,
        accepted_deleted_lines,
    }
}

fn unified_diff_hunk_lengths(header: &str) -> Option<(u64, u64)> {
    let mut ranges = header.split_ascii_whitespace();
    let old = unified_diff_range_length(ranges.next()?.strip_prefix('-')?)?;
    let new = unified_diff_range_length(ranges.next()?.strip_prefix('+')?)?;
    (ranges.next()? == "@@" && (old != 0 || new != 0)).then_some((old, new))
}

fn unified_diff_range_length(range: &str) -> Option<u64> {
    let (start, length) = range.split_once(',').unwrap_or((range, "1"));
    start.parse::<u64>().ok()?;
    length.parse().ok()
}
