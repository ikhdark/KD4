//! Finds the stack traces that runtimes print into arbitrary command output.

mod call_sites;
mod powershell;
mod python;
mod rust_panic;

use std::borrow::Cow;

use super::source_path;

const MAX_TRACES: usize = 32;
const MAX_FRAMES: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct StackFrame {
    /// As the runtime prints it, so a method may come with its type or module.
    pub function: Option<String>,
    pub path: String,
    pub line: u32,
    pub column: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct StackTrace {
    /// The error or panic text.
    pub message: Option<String>,
    /// Innermost first. Frames without a source file, and those inside the runtime, are left out.
    pub frames: Vec<StackFrame>,
}

/// What one recognizer read, and the line after it.
struct Found {
    trace: StackTrace,
    next: usize,
}

/// Every trace of a text, in the order printed. Chained errors are traces of their own.
/// Only the last 64 MiB of a longer text are read.
pub fn parse_stack_traces(text: &str) -> Vec<StackTrace> {
    let text = without_escapes(tail(text));
    let lines: Vec<&str> = text.lines().collect();
    let mut traces: Vec<StackTrace> = Vec::new();
    let mut at = 0;
    while at < lines.len() && traces.len() < MAX_TRACES {
        let found = rust_panic::read(&lines, at)
            .or_else(|| python::read(&lines, at))
            .or_else(|| call_sites::read(&lines, at))
            .or_else(|| powershell::read(&lines, at));
        let Some(Found { mut trace, next }) = found else {
            at += 1;
            continue;
        };
        at = next.max(at + 1);
        trace.frames.truncate(MAX_FRAMES);
        let Some(innermost) = trace.frames.first() else {
            continue;
        };
        // PowerShell shows where an error arose, and scripts then print its full stack.
        if let Some(StackTrace { frames, .. }) = traces.last_mut()
            && let [only] = frames.as_slice()
            && only.function.is_none()
            && innermost.function.is_some()
            && (&only.path, only.line) == (&innermost.path, innermost.line)
        {
            *frames = trace.frames;
        } else {
            traces.push(trace);
        }
    }
    traces
}

fn tail(text: &str) -> &str {
    let mut start = text.len().saturating_sub(super::MAX_INPUT_BYTES);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// Removes terminal colours and other escape sequences.
fn without_escapes(text: &str) -> Cow<'_, str> {
    let Some((before, mut rest)) = text.split_once('\u{1b}') else {
        return Cow::Borrowed(text);
    };
    let mut plain = String::with_capacity(text.len());
    plain.push_str(before);
    loop {
        rest = match rest.as_bytes().first() {
            // Parameters up to a final byte, which is a letter for colours.
            Some(b'[') => {
                let end = rest[1..]
                    .find(|character: char| !matches!(character, ' '..='?'))
                    .map_or(rest.len(), |end| end + 1);
                let mut after = rest[end..].chars();
                if after
                    .as_str()
                    .starts_with(|character: char| matches!(character, '@'..='~'))
                {
                    after.next();
                }
                after.as_str()
            }
            // Titles and links run to a bell or to the next escape, which is then read as its own.
            Some(b']') => match rest.find(['\u{7}', '\u{1b}', '\n']) {
                Some(end) if rest.as_bytes()[end] == 7 => &rest[end + 1..],
                Some(end) => &rest[end..],
                None => "",
            },
            Some(b' '..=b'~') => &rest[1..],
            _ => rest,
        };
        let Some((text, next)) = rest.split_once('\u{1b}') else {
            plain.push_str(rest);
            return Cow::Owned(plain);
        };
        plain.push_str(text);
        rest = next;
    }
}

/// Splits `path:line` or `path:line:column`, where the path may hold a drive letter.
fn location(text: &str) -> Option<(&str, u32, Option<u32>)> {
    let (rest, last) = text.rsplit_once(':')?;
    let last = position(last)?;
    if let Some((path, line)) = rest.rsplit_once(':')
        && let Some(line) = position(line)
    {
        return Some((path, line, Some(last)));
    }
    Some((rest, last, None))
}

fn position(text: &str) -> Option<u32> {
    if text.bytes().all(|byte| byte.is_ascii_digit()) {
        text.parse().ok()
    } else {
        None
    }
}

/// A frame in a source file; `None` for the insides of a runtime and for code without a file.
fn frame(function: Option<&str>, path: &str, line: u32, column: Option<u32>) -> Option<StackFrame> {
    let path = match source_path::from_file_url(path) {
        Some(path) => path,
        None if path.contains("://") => return None,
        None => path.to_owned(),
    };
    let has_file = !path.is_empty()
        && !path.starts_with(['<', '['])
        && !path.starts_with("node:")
        && !path.starts_with("internal/");
    let function = function
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    (has_file && line > 0).then_some(StackFrame {
        function,
        path,
        line,
        column,
    })
}

fn indentation(line: &str) -> usize {
    line.len() - line.trim_start().len()
}
