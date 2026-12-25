//! Owns choosing which failure lines of validation output are shown.

use codex_tools::ToolOutputProjectionRange;

const MAX_FAILURE_DIAGNOSTIC_BYTES: usize = 12 * 1024;

const MAX_FAILURE_DIAGNOSTIC_LINES: usize = 200;

struct DiagnosticWindow {
    start: usize,
    end: usize,
    start_line: usize,
    end_line: usize,
}

impl DiagnosticWindow {
    fn range(&self, id: &str) -> Option<ToolOutputProjectionRange> {
        (!id.is_empty() && self.end > self.start).then(|| ToolOutputProjectionRange {
            id: id.to_string(),
            start_line: self.start_line,
            end_line: self.end_line,
        })
    }
}

fn diagnostic_window(text: &str) -> DiagnosticWindow {
    use std::collections::VecDeque;
    let mut tail = VecDeque::new();
    let mut offset = 0;
    let mut line_count = 0;
    let mut found_critical = false;
    let (mut start, mut end, mut start_line, mut end_line) = (0, 0, 1, 0);
    for line in text.split_inclusive('\n') {
        line_count += 1;
        let next = offset + line.len();
        if !found_critical {
            tail.push_back((offset, line_count));
            while tail.front().is_some_and(|&(first, number)| {
                next - first > MAX_FAILURE_DIAGNOSTIC_BYTES
                    || line_count - number >= MAX_FAILURE_DIAGNOSTIC_LINES
            }) {
                tail.pop_front();
            }
            if codex_command_analysis::shell_output_summary::is_critical_output_line(line) {
                found_critical = true;
                start = offset;
                end = start;
                start_line = line_count;
                end_line = line_count - 1;
            }
        }
        if found_critical
            && end == offset
            && next - start <= MAX_FAILURE_DIAGNOSTIC_BYTES
            && line_count - start_line < MAX_FAILURE_DIAGNOSTIC_LINES
        {
            end = next;
            end_line = line_count;
        }
        offset = next;
    }
    if text.len() <= MAX_FAILURE_DIAGNOSTIC_BYTES && line_count <= MAX_FAILURE_DIAGNOSTIC_LINES {
        (start, end, start_line, end_line) = (0, text.len(), 1, line_count);
    } else if !found_critical {
        (start, start_line) = tail.front().copied().unwrap_or((text.len(), line_count + 1));
        (end, end_line) = (text.len(), line_count);
    }
    DiagnosticWindow { start, end, start_line, end_line }
}

pub(crate) fn validation_diagnostic_range(
    id: &str,
    canonical_output: &[u8],
) -> Option<ToolOutputProjectionRange> {
    if id.is_empty() || canonical_output.is_empty() {
        return None;
    }
    diagnostic_window(std::str::from_utf8(canonical_output).ok()?).range(id)
}
