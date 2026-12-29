//! Finds the first reason that a failed output gives, with the lines that belong to it.

use std::borrow::Cow;

use codex_utils_output_truncation::PYTHON_TRACEBACK_HEADER;

use super::ascii_case::starts_with_ascii_case;
use super::selection::diagnostic_text;
use super::selection::is_critical_output_line;
use super::selection::names_failed_test;

const MAX_LINES: usize = 4;

/// PowerShell puts this line between the kind of an error and its position and message.
const POWERSHELL_ERROR_HEADER: &str = "Line |";
/// Jest heads the console output of a file like a failure.
const JEST_CONSOLE_HEADER: &str = "● Console";

/// The lines, by index and in the order in which they are read.
pub fn first_diagnosis(output: &str) -> Vec<usize> {
    let lines = output.lines().map(diagnostic_text).collect::<Vec<_>>();
    let Some(start) = lines.iter().position(|line| is_reason(line)) else {
        return lines.iter().position(|line| names_failed_test(line.trim_start()))
            .map(|name| failed_test(&lines, name))
            .unwrap_or_default();
    };
    let next = next_with_text(&lines, start);
    let headed = next.filter(|_| lines[start].trim_end().ends_with(':'));
    if let Some(header) = [Some(start), headed].into_iter().flatten()
        .find(|&index| lines[index].trim() == POWERSHELL_ERROR_HEADER)
    {
        return powershell_message(&lines, header);
    }
    // unittest names the test in the line above the traceback.
    let (name, header) = match next.filter(|&next| is_traceback(&lines[next])) {
        Some(next) => (Some(start), Some(next)),
        None => (
            lines[..start].iter().rposition(|line| has_text(line))
                .filter(|&previous| names_failed_test(lines[previous].trim_start())),
            is_traceback(&lines[start]).then_some(start),
        ),
    };
    // A traceback ends with its exception, the first line that is not indented.
    let reason = header
        .and_then(|header| {
            (header + 1..lines.len())
                .find(|&index| has_text(&lines[index]) && indent(&lines[index]) <= indent(&lines[header]))
        })
        .unwrap_or(start);
    let mut found = name.into_iter().collect::<Vec<_>>();
    found.extend(block(&lines, reason, MAX_LINES));
    found
}

fn is_reason(line: &str) -> bool {
    let trimmed = line.trim_start();
    if starts_with_ascii_case(trimmed, "failures:") || names_failed_test(trimmed) {
        return false;
    }
    is_critical_output_line(line)
        || trimmed.trim_end() == POWERSHELL_ERROR_HEADER
        || trimmed.starts_with("● ") && trimmed.trim_end() != JEST_CONSOLE_HEADER
}

fn is_traceback(line: &str) -> bool {
    starts_with_ascii_case(line.trim_start(), PYTHON_TRACEBACK_HEADER)
}

/// Lines that only draw say nothing on their own.
fn has_text(line: &str) -> bool {
    line.contains(char::is_alphanumeric)
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

fn next_with_text(lines: &[Cow<'_, str>], index: usize) -> Option<usize> {
    (index + 1..lines.len()).find(|&next| has_text(&lines[next]))
}

/// `go test -v` prints the messages of a test before its result.
fn failed_test(lines: &[Cow<'_, str>], name: usize) -> Vec<usize> {
    let mut found = block(lines, name, MAX_LINES);
    if found.len() == 1 {
        let logged = lines[..name].iter().rev()
            .take(MAX_LINES - 1)
            .take_while(|line| indent(line) > indent(&lines[name]) && line.contains("_test.go:"))
            .count();
        found.splice(..0, name - logged..name);
    }
    found
}

/// What a line introduces is indented below it, or is the next text after a colon.
fn block(lines: &[Cow<'_, str>], head: usize, limit: usize) -> Vec<usize> {
    let mut found = vec![head];
    for (index, line) in lines.iter().enumerate().skip(head + 1) {
        if found.len() == limit {
            break;
        }
        if !has_text(line) {
            continue;
        }
        let introduced = found.len() == 1 && lines[head].trim_end().ends_with(':');
        let is_stack_frame = line.trim_start().starts_with("at ");
        // After a gap, one column is only the margin of a closing summary.
        let margin = usize::from(!has_text(&lines[index - 1]));
        if is_stack_frame || !introduced && indent(line) <= indent(&lines[head]) + margin {
            break;
        }
        found.push(index);
    }
    found
}

fn powershell_message(lines: &[Cow<'_, str>], header: usize) -> Vec<usize> {
    let after = |index: usize| lines.get(index).and_then(|line| line.trim_start().strip_prefix('|'));
    let Some(underline) = (header + 1..lines.len())
        .take_while(|&index| !lines[index].trim().is_empty())
        .find(|&index| after(index).is_some_and(|rest| rest.contains('~') && !has_text(rest)))
    else {
        return Vec::new();
    };
    (underline + 1..lines.len())
        .take_while(|&index| after(index).is_some_and(has_text))
        .take(MAX_LINES)
        .collect()
}
