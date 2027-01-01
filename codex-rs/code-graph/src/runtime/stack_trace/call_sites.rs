//! Traces with one `at ...` line per call: JavaScript engines and .NET.

use super::Found;
use super::StackFrame;
use super::StackTrace;
use super::frame;
use super::location;
use crate::runtime::source_path;

/// How far above its calls the message of an error, or the place of a syntax error, may start.
const MAX_MESSAGE_LINES: usize = 10;

pub(super) fn read(lines: &[&str], at: usize) -> Option<Found> {
    call_site(lines.get(at)?)?;
    let mut frames = Vec::new();
    let mut next = at;
    for line in lines.iter().skip(at) {
        match call_site(line) {
            Some(found) => frames.extend(found),
            // Node shortens the calls that an error shares with its cause; .NET marks where an
            // inner exception ends and the outer one goes on.
            None if line.trim_start().starts_with("... ")
                || line.trim_start().starts_with("--- End of ") => {}
            None => break,
        }
        next += 1;
    }
    let message = message(lines, at);
    // The calls of a syntax error are those that loaded the file, not the place in it.
    if message
        .as_ref()
        .is_some_and(|message| message.starts_with("SyntaxError"))
        && let Some(origin) = syntax_error_place(lines, at)
        && !frames
            .iter()
            .any(|frame| frame.path == origin.path && frame.line == origin.line)
    {
        frames.insert(0, origin);
    }
    Some(Found {
        trace: StackTrace { message, frames },
        next,
    })
}

/// The outer `None` means the line is no call; the inner one means it is a call without a file.
fn call_site(line: &str) -> Option<Option<StackFrame>> {
    let call = line.trim().strip_prefix("at ")?;
    // Node prints further properties of the error in braces after the last call.
    let call = call.strip_suffix(" {").unwrap_or(call);
    // The word before the number is translated on other languages of Windows.
    if let Some((method, place)) = call.rsplit_once(") in ")
        && let Some((path, line)) = place.rsplit_once(':')
        && let Some(line) = line.rsplit(' ').next().and_then(|line| line.parse().ok())
    {
        let method = method.split_once('(').map_or(method, |(name, _)| name);
        return Some(frame(Some(method), path, line, None));
    }
    let call = call.strip_prefix("async ").unwrap_or(call);
    if let Some(call) = call.strip_suffix(')') {
        let Some((function, place)) = call.split_once(" (") else {
            return Some(None);
        };
        let function = function
            .split_once(" [as ")
            .map_or(function, |(name, _)| name);
        // Code from `eval` names the place of the call to `eval`, which has no line of its own.
        let place = location(place).filter(|(path, ..)| !path.starts_with("eval at "));
        return Some(
            place.and_then(|(path, line, column)| frame(Some(function), path, line, column)),
        );
    }
    let (path, line, column) = location(call)?;
    let is_path = path.contains("://") || source_path::is_absolute(path) || !path.contains(' ');
    (is_path && column.is_some()).then(|| frame(None, path, line, column))
}

/// The error above the first call. Its text can take several lines, so this looks for the one
/// that names an error type and otherwise takes the line right above.
fn message(lines: &[&str], calls: usize) -> Option<String> {
    let mut start = None;
    for (index, line) in lines
        .iter()
        .enumerate()
        .take(calls)
        .rev()
        .take(MAX_MESSAGE_LINES)
    {
        let line = line.trim();
        if line.is_empty() || call_site(line).is_some() {
            break;
        }
        start.get_or_insert(index);
        if names_error(line) {
            start = Some(index);
            // .NET prints the inner exception under the outer one.
            if !line.starts_with("---> ") {
                break;
            }
        }
    }
    let text = lines[start?..calls]
        .iter()
        .map(|line| line.trim_end())
        .collect::<Vec<_>>()
        .join("\n");
    Some(without_label(text.trim()).to_owned())
}

fn without_label(line: &str) -> &str {
    [
        "Uncaught ",
        "[cause]: ",
        "Unhandled exception. ",
        "Unhandled Exception: ",
        "---> ",
    ]
    .iter()
    .find_map(|label| line.strip_prefix(label))
    .unwrap_or(line)
}

fn names_error(line: &str) -> bool {
    let name = without_label(line)
        .split([':', ' '])
        .next()
        .unwrap_or_default();
    name.ends_with("Error") || name.ends_with("Exception")
}

/// Node prints `path:line` and the source above the message of a syntax error.
fn syntax_error_place(lines: &[&str], calls: usize) -> Option<StackFrame> {
    lines
        .iter()
        .take(calls)
        .rev()
        .take(MAX_MESSAGE_LINES)
        .find_map(|line| {
            let (path, line, None) = location(line.trim())? else {
                return None;
            };
            let is_file = path.starts_with("file://") || source_path::is_absolute(path);
            if is_file {
                frame(None, path, line, None)
            } else {
                None
            }
        })
}
