//! Python tracebacks, including exception groups and syntax errors.

use super::Found;
use super::StackFrame;
use super::StackTrace;
use super::frame;
use super::indentation;

const HEADER: &str = "Traceback (most recent call last):";
/// Source and marker lines between the place of a syntax error and its message.
const MAX_SYNTAX_LINES: usize = 4;

pub(super) fn read(lines: &[&str], at: usize) -> Option<Found> {
    let line = lines.get(at)?;
    let Some((before, _)) = line.split_once(HEADER) else {
        return syntax_error(lines, at);
    };
    // Exception groups draw a `|` in front of each of their lines.
    let grouped = before.trim_start().starts_with(['+', '|']);
    let level = if grouped { 1 } else { indentation(line) };
    let mut frames = Vec::new();
    let mut message = None;
    let mut next = at + 1;
    for line in lines.iter().skip(at + 1) {
        let line = match line.trim_start().strip_prefix('|') {
            Some(inside) if grouped => inside,
            _ => line,
        };
        if line.trim().is_empty() || (grouped && line.trim_start().starts_with('+')) {
            break;
        }
        next += 1;
        if indentation(line) <= level {
            message = Some(line.trim().to_owned());
            break;
        }
        frames.extend(place(line));
    }
    frames.reverse();
    Some(Found {
        trace: StackTrace { message, frames },
        next,
    })
}

/// A script that does not parse prints its place without a header.
fn syntax_error(lines: &[&str], at: usize) -> Option<Found> {
    let origin = place(lines.get(at)?).filter(|frame| frame.function.is_none())?;
    for next in at + 1..=at + MAX_SYNTAX_LINES {
        let line = lines.get(next)?.trim();
        if ["SyntaxError:", "IndentationError:", "TabError:"]
            .iter()
            .any(|kind| line.starts_with(kind))
        {
            let trace = StackTrace {
                message: Some(line.to_owned()),
                frames: vec![origin],
            };
            return Some(Found {
                trace,
                next: next + 1,
            });
        }
    }
    None
}

/// `File "path", line 3, in name`; a syntax error has no name.
fn place(line: &str) -> Option<StackFrame> {
    let (path, rest) = line
        .trim()
        .strip_prefix("File \"")?
        .rsplit_once("\", line ")?;
    let (line, function) = match rest.split_once(", in ") {
        Some((line, function)) => (line, Some(function)),
        None => (rest, None),
    };
    frame(function, path, line.parse().ok()?, None)
}
